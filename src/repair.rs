//! Repairs for statements PostgreSQL rejects and MySQL accepts.
//!
//! These cover differences the translator cannot settle because they depend on the
//! schema or the data: what type a column has, how its name is capitalised, which key
//! a duplicate violated. PostgreSQL's error names the exact token at fault, so each
//! repair changes only that and the statement is run again.

use std::ops::ControlFlow;

use sqlparser::ast::{
    Assignment, AssignmentTarget, Expr, Insert, ObjectName, OnConflictAction, OnInsert,
    SetExpr, Statement, VisitMut, VisitorMut,
};
use tokio_postgres::{error::ErrorPosition, Client, Error};

use crate::{executor::PgParam, parser::parse_postgres_sql, semantics::ALL_COLUMNS_MARKER};

/// A failed attempt. `offset` is how far the statement was shifted by any wrapper it
/// was executed in, so error positions can be mapped back onto it.
pub struct Failure {
    pub error: Error,
    pub offset: usize,
    /// The statement as attempted, when that differs from the one the caller holds.
    pub attempted: Option<String>,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Failure { error, offset: 0, attempted: None }
    }
}

impl Failure {
    pub fn code(&self) -> &str {
        self.error.code().map(|c| c.code()).unwrap_or_default()
    }

    /// Whether a value could not be stored in its column.
    pub fn is_unfit_value(&self) -> bool {
        matches!(self.code(), "22001" | "22003" | "22007" | "22008" | "22P02" | "23502" | "42804")
    }

    fn message(&self) -> &str {
        self.error.as_db_error().map(|e| e.message()).unwrap_or_default()
    }

    /// Byte offset in `sql` of the token at fault. PostgreSQL counts characters from 1.
    fn position(&self, sql: &str) -> Option<usize> {
        let Some(ErrorPosition::Original(position)) = self.error.as_db_error()?.position() else {
            return None;
        };
        let index = (*position as usize).checked_sub(1 + self.offset)?;
        sql.char_indices().map(|(i, _)| i).chain([sql.len()]).nth(index)
    }

    /// The bind parameter the error names, counting from 0.
    fn parameter(&self) -> Option<usize> {
        let place = self.error.as_db_error()?.where_()?;
        number_after(place, "parameter $")
    }
}

fn number_after(text: &str, marker: &str) -> Option<usize> {
    let rest = &text[text.find(marker)? + marker.len()..];
    let digits = rest.chars().take_while(char::is_ascii_digit).collect::<String>();
    digits.parse::<usize>().ok()?.checked_sub(1)
}

fn quoted_in_message(message: &str) -> Option<&str> {
    let start = message.find('"')? + 1;
    let end = message.rfind('"')?;
    (end >= start).then(|| &message[start..end])
}

/// End of the token (string literal, quoted or bare identifier, number) at `start`.
fn token_end(sql: &str, start: usize) -> usize {
    let bytes = sql.as_bytes();
    let quote = match bytes.get(start) {
        Some(q @ (b'\'' | b'"')) => *q,
        _ => {
            let len = sql[start..].find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(sql.len() - start);
            return start + len;
        }
    };
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn splice(sql: &str, start: usize, end: usize, with: &str) -> String {
    format!("{}{with}{}", &sql[..start], &sql[end..])
}

fn starts_with_word(sql: &str, word: &str) -> bool {
    sql.trim_start().get(..word.len()).is_some_and(|s| s.eq_ignore_ascii_case(word))
}

/// The number MySQL reads from the front of a string.
fn numeric_prefix(text: &str) -> &str {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let mut i = usize::from(matches!(bytes.first(), Some(b'-' | b'+')));
    let digits_from = i;
    let mut seen_dot = false;
    while i < bytes.len() && (bytes[i].is_ascii_digit() || (bytes[i] == b'.' && !seen_dot)) {
        seen_dot |= bytes[i] == b'.';
        i += 1;
    }
    if i == digits_from || &text[digits_from..i] == "." { "0" } else { &text[..i] }
}

/// A value PostgreSQL could not read as the type it was used as.
pub fn repair_literal(sql: &str, params: &mut [PgParam], failure: &Failure) -> Option<String> {
    if !matches!(failure.code(), "22P02" | "22007" | "22008") {
        return None;
    }
    let message = failure.message();
    let text = quoted_in_message(message)?.to_string();

    let replacement = if text.starts_with("0000-00-00") {
        // MySQL's zero date is held as -infinity, which sorts the same way.
        "-infinity".to_string()
    } else if failure.code() == "22P02" {
        let is_integer = ["integer", "bigint", "smallint"].iter().any(|t| message.contains(&format!("type {t}")));
        let is_number = is_integer || ["numeric", "double precision", "real"].iter().any(|t| message.contains(&format!("type {t}")));
        if !is_number {
            return None;
        }
        let whole = text.trim().parse::<f64>().ok();
        // Storing a non-number is an error in MySQL too (strict mode); comparing
        // with one is not.
        let storing = starts_with_word(sql, "INSERT") || starts_with_word(sql, "WITH INSERTED") || in_set_clause(sql, failure);
        if storing && whole.is_none() {
            return None;
        }
        let number = whole.map(|n| n.to_string()).unwrap_or_else(|| numeric_prefix(&text).to_string());
        if is_integer {
            let parsed = number.parse::<f64>().ok()?;
            if storing || parsed.fract() == 0.0 {
                format!("{:.0}", parsed.round())
            } else if let Some(index) = failure.parameter() {
                // `int_column = ?` with 1.5: as a decimal, which it does not equal.
                return cast_parameter(sql, index + 1, "numeric");
            } else {
                return widen_literal(sql, failure, &number);
            }
        } else {
            number
        }
    } else {
        // Comparing with something that is no date: MySQL reads what it can of it.
        let start = failure.position(sql)?;
        let storing = is_data_change(sql) && !sql[..start].to_ascii_uppercase().contains(" WHERE ");
        if storing || sql.as_bytes().get(start) != Some(&b'\'') || message.contains("type interval") || sql[..start].ends_with("mw_ts(") {
            return None;
        }
        let end = token_end(sql, start);
        return Some(splice(sql, start, end, &format!("mw_ts({})", &sql[start..end])));
    };

    if let Some(param) = failure.parameter().and_then(|i| params.get_mut(i)) {
        *param = PgParam::Text(replacement);
        return Some(sql.to_string());
    }
    if let Some(start) = failure.position(sql) {
        if sql.as_bytes().get(start) == Some(&b'\'') {
            return Some(splice(sql, start, token_end(sql, start), &format!("'{replacement}'")));
        }
    }
    let literal = format!("'{text}'");
    sql.contains(&literal).then(|| sql.replace(&literal, &format!("'{replacement}'")))
}

/// `int_column = '1.5'` compares as decimals in MySQL.
fn widen_literal(sql: &str, failure: &Failure, number: &str) -> Option<String> {
    let start = failure.position(sql)?;
    (sql.as_bytes().get(start) == Some(&b'\'')).then(|| splice(sql, start, token_end(sql, start), &format!("{number}::numeric")))
}

fn in_set_clause(sql: &str, failure: &Failure) -> bool {
    if !starts_with_word(sql, "UPDATE") {
        return false;
    }
    let upper = sql.to_ascii_uppercase();
    match (failure.position(sql), upper.rfind(" WHERE ")) {
        (Some(position), Some(filter)) => position < filter,
        _ => true,
    }
}

/// An untyped bind parameter. MySQL parameters carry their own type; as text the
/// coercion functions and operators can deal with them.
pub fn repair_parameter_type(sql: &str, failure: &Failure) -> Option<String> {
    if !matches!(failure.code(), "42P18" | "42P08") {
        return None;
    }
    cast_parameter(sql, number_after(failure.message(), "parameter $")? + 1, "text")
}

/// Declares the type of the parameter `$index` wherever it has none.
fn cast_parameter(sql: &str, index: usize, data_type: &str) -> Option<String> {
    let marker = format!("${index}");
    let mut out = String::with_capacity(sql.len() + 16);
    let mut rest = sql;
    let mut changed = false;
    while let Some(at) = rest.find(&marker) {
        let after = &rest[at + marker.len()..];
        out.push_str(&rest[..at]);
        let whole = !after.starts_with(|c: char| c.is_ascii_digit());
        if whole && !after.starts_with("::") && !after.to_ascii_uppercase().starts_with(" AS ") {
            out.push_str(&format!("CAST({marker} AS {data_type})"));
            changed = true;
        } else {
            out.push_str(&marker);
        }
        rest = after;
    }
    out.push_str(rest);
    changed.then_some(out)
}

/// A column or table referred to in different capitals than it was created with.
/// MySQL column names are case-insensitive; PostgreSQL folds the reference to lower
/// case and then looks for exactly that.
pub async fn repair_identifier_case(client: &Client, sql: &str, failure: &Failure) -> Option<String> {
    let code = failure.code();
    if code != "42703" && code != "42P01" {
        return None;
    }
    let mut start = failure.position(sql)?;
    let mut end = token_end(sql, start);
    // The position of a qualified name is its first part; walk to the part at fault.
    let missing = failure.message().split_whitespace().nth(1)?.trim_matches('"').to_string();
    let wanted = missing.rsplit('.').next()?.trim_matches('"').to_string();
    while !sql[start..end].trim_matches('"').eq_ignore_ascii_case(&wanted) {
        if sql.as_bytes().get(end) != Some(&b'.') {
            return None;
        }
        start = end + 1;
        end = token_end(sql, start);
    }
    let current = sql[start..end].to_string();

    let actual: Option<String> = if code == "42703" {
        let rows = client
            .query(
                "SELECT DISTINCT a.attname::text FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
                 WHERE lower(a.attname) = lower($1) AND a.attnum > 0 AND NOT a.attisdropped \
                   AND (c.relnamespace = ANY(current_schemas(false)::regnamespace[]) OR c.relnamespace = pg_my_temp_schema()) \
                   AND position(lower(c.relname) IN lower($2)) > 0",
                &[&wanted, &sql],
            )
            .await
            .ok()?;
        // Two tables may capitalise it differently; only an unambiguous answer is safe.
        let mut names = rows.iter().map(|r| r.get::<_, String>(0)).filter(|n| format!("\"{n}\"") != current && *n != wanted);
        match (names.next(), names.next()) {
            (Some(name), None) => Some(name),
            _ => None,
        }
    } else {
        client
            .query_opt(
                "SELECT min(c.relname::text) FROM pg_class c WHERE lower(c.relname) = lower($1) AND c.relkind IN ('r','v','p','m') \
                   AND (c.relnamespace = ANY(current_schemas(false)::regnamespace[]) OR c.relnamespace = pg_my_temp_schema()) \
                 HAVING count(*) = 1",
                &[&wanted],
            )
            .await
            .ok()?
            .and_then(|row| row.get::<_, Option<String>>(0))
            .filter(|name| *name != wanted)
    };
    Some(splice(sql, start, end, &quote(&actual?)))
}

pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub struct Column {
    pub name: String,
    pub data_type: String,
    pub not_null: bool,
}

impl Column {
    pub fn is_text(&self) -> bool {
        self.data_type == "text" || self.data_type.starts_with("character")
    }
}

pub async fn table_columns(client: &Client, table: &str) -> Option<Vec<Column>> {
    let rows = client
        .query(
            "SELECT attname::text, format_type(atttypid, atttypmod), attnotnull AND attidentity = '' FROM pg_attribute \
             WHERE attrelid = to_regclass($1) AND attnum > 0 AND NOT attisdropped ORDER BY attnum",
            &[&table],
        )
        .await
        .ok()?;
    (!rows.is_empty()).then(|| rows.iter().map(|r| Column { name: r.get(0), data_type: r.get(1), not_null: r.get(2) }).collect())
}

/// Column lists of the table's unique indexes, the primary key first.
async fn unique_keys(client: &Client, table: &str) -> Vec<(String, String)> {
    client
        .query(
            "SELECT c.relname::text, substring(pg_get_indexdef(i.indexrelid) from 'USING \\w+ (\\(.*?\\))(?: INCLUDE| NULLS| WITH| WHERE|$)') \
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
             WHERE i.indrelid = to_regclass($1) AND i.indisunique AND i.indpred IS NULL \
             ORDER BY i.indisprimary DESC, i.indexrelid",
            &[&table],
        )
        .await
        .map(|rows| rows.iter().filter_map(|r| Some((r.get(0), r.get::<_, Option<String>>(1)?))).collect())
        .unwrap_or_default()
}

fn parse_insert(sql: &str) -> Option<Insert> {
    match parse_postgres_sql(sql).ok()?.into_iter().next()? {
        Statement::Insert(insert) => Some(insert),
        _ => None,
    }
}

/// The conflict clause as `(start, end)` offsets of its `(target)`, plus where the
/// whole clause starts.
fn conflict_clause(sql: &str) -> Option<(usize, usize, usize)> {
    let clause = find_outside_quotes(sql, "ON CONFLICT")?;
    let after = clause + "ON CONFLICT".len();
    let open = after + sql[after..].find(|c: char| !c.is_whitespace())?;
    if sql.as_bytes()[open] != b'(' {
        return None;
    }
    let mut depth = 0;
    let mut i = open;
    while i < sql.len() {
        match sql.as_bytes()[i] {
            b'"' | b'\'' => {
                i = token_end(sql, i);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open, i + 1, clause));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub fn find_outside_quotes(sql: &str, keyword: &str) -> Option<usize> {
    let mut i = 0;
    while i < sql.len() {
        let byte = sql.as_bytes()[i];
        if byte == b'\'' || byte == b'"' {
            i = token_end(sql, i);
            continue;
        }
        if sql.is_char_boundary(i) && sql.get(i..i + keyword.len()).is_some_and(|s| s.eq_ignore_ascii_case(keyword)) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Points `ON CONFLICT` at the key the duplicate really violates.
///
/// `ON DUPLICATE KEY UPDATE` and `REPLACE` apply to whichever unique key is hit, but
/// PostgreSQL has to be told one. The translator guesses; this corrects the guess from
/// the catalog when it is not a key at all, and from the violation when it is the
/// wrong one.
pub async fn repair_conflict(client: &Client, sql: &str, failure: &Failure) -> Option<String> {
    let code = failure.code();
    let marked = sql.contains(ALL_COLUMNS_MARKER);
    if !(code == "42P10" || code == "23505" || (marked && code == "42703")) {
        return None;
    }
    let (open, close, clause) = conflict_clause(sql)?;
    let table = crate::executor::insert_table_reference(sql)?;
    let keys = unique_keys(client, &table).await;
    let target = if code == "23505" {
        let violated = failure.error.as_db_error()?.constraint()?;
        keys.iter().find(|(name, _)| name == violated).map(|(_, columns)| columns.clone())?
    } else {
        match keys.first() {
            Some((_, columns)) => columns.clone(),
            // Without a unique key nothing can conflict.
            None => return Some(sql[..clause].trim_end().to_string()),
        }
    };
    if sql[open..close] == target && !marked {
        return None;
    }
    let mut repaired = splice(sql, open, close, &target);
    if marked {
        let marker = quote(ALL_COLUMNS_MARKER);
        let all = table_columns(client, &table)
            .await?
            .iter()
            .map(|c| format!("{0} = excluded.{0}", quote(&c.name)))
            .collect::<Vec<_>>()
            .join(", ");
        repaired = repaired.replace(&format!("{marker} = excluded.{marker}"), &all);
    }
    Some(repaired)
}

/// Decodes binary strings assigned to text columns.
pub async fn decode_assigned_bytes(client: &Client, sql: &str) -> Option<String> {
    let mut statement = parse_postgres_sql(sql).ok()?.into_iter().next()?;
    let (table, assignments) = assignments_of(&mut statement)?;
    let binary = |value: &Expr| value.to_string().starts_with("decode('");
    if !assignments.iter().any(|assignment| binary(&assignment.value)) {
        return None;
    }
    let columns = table_columns(client, &table).await?;
    let mut changed = false;
    for Assignment { target, value } in assignments.iter_mut() {
        if binary(value) && assigned_column(target, &columns).is_some_and(Column::is_text) {
            *value = parse_expr(&format!("mw_text({value})"))?;
            changed = true;
        }
    }
    changed.then(|| statement.to_string())
}

/// The table and assignments of `UPDATE ... SET` or `ON CONFLICT DO UPDATE SET`.
fn assignments_of(statement: &mut Statement) -> Option<(String, &mut Vec<Assignment>)> {
    match statement {
        Statement::Update(update) => match &update.table.relation {
            sqlparser::ast::TableFactor::Table { name, .. } => Some((name.to_string(), &mut update.assignments)),
            _ => None,
        },
        Statement::Insert(insert) => {
            let table = insert.table.to_string();
            match &mut insert.on {
                Some(OnInsert::OnConflict(conflict)) => match &mut conflict.action {
                    OnConflictAction::DoUpdate(update) => Some((table, &mut update.assignments)),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

fn assigned_column<'a>(target: &AssignmentTarget, columns: &'a [Column]) -> Option<&'a Column> {
    let AssignmentTarget::ColumnName(ObjectName(parts)) = target else { return None };
    let ident = parts.last()?.as_ident()?;
    let name = if ident.quote_style.is_some() { ident.value.clone() } else { ident.value.to_lowercase() };
    columns.iter().find(|c| c.name == name)
}

/// Casts assigned values to their column's type in `UPDATE ... SET` and
/// `ON CONFLICT DO UPDATE SET`. MySQL converts on assignment.
///
/// With `lenient` every assigned value is made to fit instead.
pub async fn repair_assignment_types(client: &Client, sql: &str, failure: &Failure, lenient: bool) -> Option<String> {
    if !(failure.code() == "42804" || lenient) || sql.contains("mw_fit_") {
        return None;
    }
    let column = failure.message().strip_prefix("column \"").and_then(|m| m.split('"').next()).unwrap_or_default().to_string();
    let mut statement = parse_postgres_sql(sql).ok()?.into_iter().next()?;
    let (table, assignments) = assignments_of(&mut statement)?;
    let columns = table_columns(client, &table).await?;
    let mut changed = false;
    for Assignment { target, value } in assignments.iter_mut() {
        let Some(target) = assigned_column(target, &columns) else { continue };
        if lenient {
            *value = parse_expr(&fit(&value.to_string(), target))?;
            changed = true;
        } else if target.name == column {
            let data_type = &target.data_type;
            let cast = cast_to(&value.to_string(), data_type);
            let text = value.to_string();
            if text.starts_with("mw_text(") || (text.starts_with("CAST(") && text.ends_with(&format!(" AS {data_type})"))) {
                return None;
            }
            *value = parse_expr(&cast)?;
            changed = true;
        }
    }
    changed.then(|| statement.to_string())
}

fn parse_expr(sql: &str) -> Option<Expr> {
    match parse_postgres_sql(&format!("SELECT {sql}")).ok()?.into_iter().next()? {
        Statement::Query(query) => match *query.body {
            SetExpr::Select(select) => match select.projection.into_iter().next()? {
                sqlparser::ast::SelectItem::UnnamedExpr(expr) => Some(expr),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// A DROP refused because of dependent views, which in MySQL are left behind.
pub fn repair_drop(sql: &str, failure: &Failure) -> Option<String> {
    if failure.code() != "2BP01" || !starts_with_word(sql, "DROP TABLE") {
        return None;
    }
    let names = sql.trim().trim_end_matches(';')["DROP TABLE".len()..].trim();
    let if_exists = names.get(..9).is_some_and(|w| w.eq_ignore_ascii_case("IF EXISTS"));
    let names = if if_exists { names[9..].trim() } else { names };
    let upper = names.to_ascii_uppercase();
    if upper.ends_with(" CASCADE") || names.contains(';') {
        return None;
    }
    let names = if upper.ends_with(" RESTRICT") { &names[..names.len() - 9] } else { names };
    Some(drop_call("TABLE", crate::session::split_top_level(names).into_iter(), if_exists))
}

/// Splits a query that PostgreSQL cannot lock rows for into a plain locking read of the
/// same rows and the query without its locking clause.
///
/// Also returns which of the parameters the first one uses, as it is numbered anew.
pub fn split_locking_read(sql: &str) -> Option<(String, Vec<usize>, String)> {
    use sqlparser::ast::{Expr, GroupByExpr, SelectItem, SetExpr, Statement};
    let mut statements = crate::parser::parse_postgres_sql(sql).ok()?;
    let [Statement::Query(query)] = statements.as_mut_slice() else { return None };
    if query.locks.is_empty() {
        return None;
    }
    let mut lock = query.clone();
    let SetExpr::Select(select) = lock.body.as_mut() else { return None };
    select.distinct = None;
    select.projection = vec![SelectItem::UnnamedExpr(Expr::value(sqlparser::ast::Value::Number("1".to_string(), false)))];
    select.group_by = GroupByExpr::Expressions(Vec::new(), Vec::new());
    select.having = None;
    lock.order_by = None;
    lock.limit_clause = None;
    query.locks.clear();

    let lock = lock.to_string();
    let (mut renumbered, mut positions, mut i) = (String::new(), Vec::new(), 0);
    while i < lock.len() {
        if let Some(end) = crate::literals::skip_opaque_postgres(&lock, i) {
            renumbered.push_str(&lock[i..end]);
            i = end;
            continue;
        }
        let digits = lock[i..].strip_prefix('$').map(|rest| rest.bytes().take_while(u8::is_ascii_digit).count()).unwrap_or(0);
        if digits > 0 {
            let position = lock[i + 1..i + 1 + digits].parse::<usize>().ok()?.checked_sub(1)?;
            let number = positions.iter().position(|&p| p == position).unwrap_or_else(|| {
                positions.push(position);
                positions.len() - 1
            });
            renumbered.push_str(&format!("${}", number + 1));
            i += 1 + digits;
            continue;
        }
        let ch = lock[i..].chars().next()?;
        renumbered.push(ch);
        i += ch.len_utf8();
    }
    Some((renumbered, positions, query.to_string()))
}

/// PostgreSQL replaces a view only if its columns stay the same.
pub fn repair_replaced_view(sql: &str, failure: &Failure) -> Option<String> {
    const HEAD: &str = "CREATE OR REPLACE VIEW ";
    if !matches!(failure.code(), "42P16") || !starts_with_word(sql, HEAD.trim_end()) {
        return None;
    }
    let rest = &sql.trim_start()[HEAD.len()..];
    let end = rest.char_indices().find(|(i, c)| (c.is_whitespace() || *c == '(') && rest[..*i].matches('"').count() % 2 == 0).map(|(i, _)| i)?;
    Some(format!("{}; CREATE VIEW {rest}", drop_call("VIEW", std::iter::once(&rest[..end]), true)))
}

/// `CALL mw_drop(...)` for objects named as in SQL.
pub fn drop_call(kind: &str, names: impl Iterator<Item = impl AsRef<str>>, if_exists: bool) -> String {
    let names = names.map(|n| crate::session::quote_literal(n.as_ref())).collect::<Vec<_>>().join(", ");
    format!("CALL mw_drop('{kind}', ARRAY[{names}], {if_exists})")
}

pub fn is_data_change(sql: &str) -> bool {
    starts_with_word(sql, "INSERT") || starts_with_word(sql, "UPDATE")
}

/// Converts an INSERT's value on assignment. A string that is no number is an error,
/// as it is in strict mode.
pub fn assign(expr: &str, data_type: &str) -> String {
    if let Some(number) = hex_number(expr, data_type) {
        return number;
    }
    match data_type {
        "bytea" => format!("mw_bytes({expr})"),
        // No cast to the length: that would cut off what does not fit.
        t if t == "text" || t.starts_with("character") => format!("mw_text({expr})"),
        t if t.starts_with("timestamp") || t.starts_with("date") || t.starts_with("time") => format!("CAST(mw_ts({expr}) AS {data_type})"),
        _ => format!("CAST({expr} AS {data_type})"),
    }
}

/// `0xFF` is a binary string, but a number where one is stored.
fn hex_number(expr: &str, data_type: &str) -> Option<String> {
    let digits = expr.strip_prefix("decode('")?.strip_suffix("', 'hex')")?;
    let numeric = ["smallint", "integer", "bigint", "real", "double", "numeric"].iter().any(|t| data_type.starts_with(t));
    (numeric && digits.len() <= 32).then(|| u128::from_str_radix(digits, 16).unwrap_or(0).to_string())
}

/// Like `assign`, but adjusts what does not fit the way non-strict MySQL does.
pub fn fit(expr: &str, column: &Column) -> String {
    let data_type = column.data_type.as_str();
    let hex = hex_number(expr, data_type);
    let expr = hex.as_deref().unwrap_or(expr);
    let or = |default: &str| if column.not_null { default.to_string() } else { "NULL".to_string() };
    let number = |low: &str, high: &str| format!("CAST(mw_fit_num(CAST(mw_num({expr}) AS numeric), {low}, {high}, {}) AS {data_type})", or("0"));
    let digits = |text: &str| text.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<usize>().ok()).collect::<Vec<_>>();
    match data_type {
        "smallint" => number("-32768", "32767"),
        "integer" => number("-2147483648", "2147483647"),
        "bigint" => number("-9223372036854775808", "9223372036854775807"),
        "real" => number("-3.402823e38", "3.402823e38"),
        "double precision" => number("-1.797693e308", "1.797693e308"),
        "text" => format!("mw_fit_text(mw_text({expr}), 2147483647, {})", or("''")),
        "bytea" if column.not_null => format!("COALESCE(mw_bytes({expr}), ''::bytea)"),
        t if t.starts_with("character varying(") => {
            format!("mw_fit_text(mw_text({expr}), {}, {})", digits(t).first().copied().unwrap_or(65535), or("''"))
        }
        t if t.starts_with("numeric(") => {
            let info = digits(t);
            let (precision, scale) = (info.first().copied().unwrap_or(10), info.get(1).copied().unwrap_or(0));
            let whole = "9".repeat(precision.saturating_sub(scale));
            let limit = format!("{}.{}", if whole.is_empty() { "0" } else { &whole }, if scale == 0 { "0".to_string() } else { "9".repeat(scale) });
            number(&format!("-{limit}"), &limit)
        }
        t if t.starts_with("timestamp") || t.starts_with("date") => {
            format!("CAST(mw_fit_ts(mw_ts({expr}), {expr} IS NOT NULL, {}) AS {data_type})", or("'-infinity'"))
        }
        t if t.starts_with("time") => {
            format!("COALESCE(CAST(mw_ts({expr}) AS {data_type}), CASE WHEN {expr} IS NOT NULL OR {} THEN CAST('00:00:00' AS {data_type}) END)", column.not_null)
        }
        _ => assign(expr, data_type),
    }
}

/// SQL converting `expr`, of whatever type, to `data_type` the way MySQL would.
pub fn cast_to(expr: &str, data_type: &str) -> String {
    match data_type {
        "boolean" => format!("CAST(mw_truth({expr}) AS boolean)"),
        "smallint" | "integer" | "bigint" => format!("CAST(mw_num({expr}) AS {data_type})"),
        "real" | "double precision" => format!("CAST(mw_num({expr}) AS {data_type})"),
        "bytea" => format!("CAST(mw_bytes({expr}) AS bytea)"),
        "jsonb" => format!("CAST(mw_text({expr}) AS jsonb)"),
        t if t.starts_with("numeric") => format!("CAST(mw_num({expr}) AS {data_type})"),
        t if t.starts_with("timestamp") || t.starts_with("date") || t.starts_with("time") => format!("CAST(mw_ts({expr}) AS {data_type})"),
        t if t == "text" || t.starts_with("character") => format!("mw_text({expr})"),
        _ => format!("CAST(mw_text({expr}) AS {data_type})"),
    }
}

/// Replaces NULL and 0 with a generated key in an INSERT's identity column, as MySQL
/// does for AUTO_INCREMENT. Returns the statement and whether any key is explicit.
pub fn generate_identity_values(sql: &str, column: &str, ordinal: usize, sequence: &str, zero_generates: bool) -> (Option<String>, bool) {
    let Some(mut insert) = parse_insert(sql) else { return (None, true) };
    let index = if insert.columns.is_empty() {
        ordinal
    } else {
        match insert.columns.iter().position(|c| if c.quote_style.is_some() { c.value == column } else { c.value.eq_ignore_ascii_case(column) }) {
            Some(index) => index,
            None => return (None, false),
        }
    };
    let next = format!("nextval('{}')", sequence.replace('\'', "''"));
    let mut changed = false;
    let mut explicit = false;
    let Some(source) = insert.source.as_mut() else { return (None, false) };
    if let SetExpr::Values(values) = source.body.as_mut() {
        for row in &mut values.rows {
            let Some(value) = row.get_mut(index) else { continue };
            match value.to_string().as_str() {
                "0" | "'0'" if !zero_generates => explicit = true,
                "NULL" | "0" | "'0'" | "''" => {
                    let Some(expr) = parse_expr(&next) else { return (None, true) };
                    *value = expr;
                    changed = true;
                }
                "DEFAULT" => {}
                text if text.starts_with('$') => {
                    let Some(expr) = parse_expr(&if zero_generates { format!("COALESCE(NULLIF(CAST({text} AS bigint), 0), {next})") } else { format!("COALESCE(CAST({text} AS bigint), {next})") }) else { return (None, true) };
                    *value = expr;
                    changed = true;
                    explicit = true;
                }
                _ => explicit = true,
            }
        }
    } else {
        explicit = true;
    }
    (changed.then(|| insert.to_string()), explicit)
}

/// COALESCE, CASE and UNION branches of different types. MySQL unifies them to a
/// string; so does this, once PostgreSQL has said they do not agree.
pub fn repair_branch_types(sql: &str, failure: &Failure) -> Option<String> {
    if failure.code() != "42804" || !failure.message().contains("cannot be matched") {
        return None;
    }
    let union = failure.message().starts_with("UNION") || failure.message().starts_with("VALUES");
    let mut statement = parse_postgres_sql(sql).ok()?.into_iter().next()?;
    struct Wrap {
        union: bool,
        changed: bool,
    }
    impl Wrap {
        fn wrap(&mut self, expr: &mut Expr) {
            let text = expr.to_string();
            if !text.starts_with("mw_text(") && !text.starts_with('\'') && text != "NULL" && !text.contains('*') {
                if let Some(wrapped) = parse_expr(&format!("mw_text({text})")) {
                    *expr = wrapped;
                    self.changed = true;
                }
            }
        }
        fn body(&mut self, body: &mut SetExpr) {
            match body {
                SetExpr::SetOperation { left, right, .. } => {
                    self.body(left);
                    self.body(right);
                }
                SetExpr::Select(select) => {
                    for item in &mut select.projection {
                        if let sqlparser::ast::SelectItem::UnnamedExpr(e) | sqlparser::ast::SelectItem::ExprWithAlias { expr: e, .. } = item {
                            self.wrap(e);
                        }
                    }
                }
                SetExpr::Query(query) => self.body(&mut query.body),
                _ => {}
            }
        }
    }
    impl VisitorMut for Wrap {
        type Break = ();
        fn pre_visit_query(&mut self, query: &mut sqlparser::ast::Query) -> ControlFlow<()> {
            if self.union && matches!(query.body.as_ref(), SetExpr::SetOperation { .. }) {
                self.body(&mut query.body);
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if self.union {
                return ControlFlow::Continue(());
            }
            match expr {
                Expr::Case { conditions, else_result, .. } => {
                    conditions.iter_mut().for_each(|w| self.wrap(&mut w.result));
                    if let Some(result) = else_result {
                        self.wrap(result);
                    }
                }
                Expr::Function(f) if matches!(f.name.to_string().to_ascii_uppercase().as_str(), "COALESCE" | "GREATEST" | "LEAST" | "NULLIF") => {
                    if let sqlparser::ast::FunctionArguments::List(list) = &mut f.args {
                        for arg in &mut list.args {
                            if let sqlparser::ast::FunctionArg::Unnamed(sqlparser::ast::FunctionArgExpr::Expr(e)) = arg {
                                self.wrap(e);
                            }
                        }
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let mut wrap = Wrap { union, changed: false };
    let _: ControlFlow<()> = VisitMut::visit(&mut statement, &mut wrap);
    wrap.changed.then(|| statement.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locking_read_is_split_from_what_cannot_lock() {
        let (lock, positions, read) = split_locking_read(
            "SELECT DISTINCT \"u\".*, $1 AS x FROM \"u\" JOIN \"p\" ON \"p\".\"u\" = \"u\".\"id\" WHERE \"p\".\"id\" IN ($3, $2) AND n <> '$9' ORDER BY s FOR UPDATE",
        )
        .unwrap();
        assert_eq!(lock, "SELECT 1 FROM \"u\" JOIN \"p\" ON \"p\".\"u\" = \"u\".\"id\" WHERE \"p\".\"id\" IN ($1, $2) AND n <> '$9' FOR UPDATE");
        assert_eq!(positions, [2, 1]);
        assert!(read.starts_with("SELECT DISTINCT") && !read.contains("FOR UPDATE"));
        assert!(split_locking_read("SELECT DISTINCT a FROM t").is_none());
    }
}
