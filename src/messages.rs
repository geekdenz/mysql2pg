//! PostgreSQL's errors in MySQL's words.
//!
//! The codes alone are not enough: applications also read the text, to find the column
//! that is missing or the key that a duplicate entry belongs to.

use std::sync::OnceLock;

use opensrv_mysql::ErrorKind;
use regex::Regex;

struct Error<'a> {
    code: &'a str,
    message: &'a str,
    raw: &'a str,
}

impl<'a> Error<'a> {
    /// Reads what `executor::format_pg_error` wrote.
    fn parse(raw: &'a str) -> Option<Self> {
        static CODE: OnceLock<Regex> = OnceLock::new();
        let code = CODE.get_or_init(|| Regex::new(r"\[([0-9A-Z]{5})\] ").expect("valid SQLSTATE regex"));
        let caps = code.captures(raw)?;
        let rest = &raw[caps.get(0)?.end()..];
        Some(Self { code: caps.get(1)?.as_str(), message: rest.split(" | ").next()?, raw })
    }

    /// The text of a field such as `detail`.
    fn field(&self, name: &str) -> Option<&'a str> {
        let at = self.raw.find(&format!(" | {name}: "))? + name.len() + 5;
        let rest = &self.raw[at..];
        let end = ["detail", "hint", "schema", "table", "column", "constraint", "index"].iter().filter_map(|next| rest.find(&format!(" | {next}: "))).min();
        Some(&rest[..end.unwrap_or(rest.len())])
    }

    /// The nth name in double quotes, without its schema.
    fn quoted(&self, nth: usize) -> Option<&'a str> {
        self.message.split('"').nth(2 * nth + 1)
    }
}

/// `statement` is the client's, `mysql8` whether it was told this is MySQL 8.
pub fn translate(kind: ErrorKind, raw: &str, statement: &str, database: Option<&str>, mysql8: bool) -> (ErrorKind, String) {
    let syntax_error = |detail: &str| format!("You have an error in your SQL syntax; {detail}");
    let Some(error) = Error::parse(raw) else {
        return match raw.strip_prefix("parse error: ").or(raw.strip_prefix("translation error: ")) {
            Some(detail) if kind as u16 == ErrorKind::ER_PARSE_ERROR as u16 => (kind, syntax_error(detail)),
            _ => (kind, raw.to_string()),
        };
    };
    let words = statement.trim_start().to_ascii_uppercase();
    let database = error.field("schema").or(database).unwrap_or("app");
    let qualified = |name: &str| if name.contains('.') { name.to_string() } else { format!("{database}.{name}") };
    let constraint = || format!("a foreign key constraint fails (`{database}`.`{}`, CONSTRAINT `{}`)", error.field("table").unwrap_or_default(), error.field("constraint").unwrap_or_default());
    let translated = match error.code {
        "42P01" if error.message.starts_with("missing FROM-clause") || error.message.starts_with("invalid reference to FROM-clause") => error.quoted(0).map(|table| {
            let column = Regex::new(&format!(r#"(?i)["`]?\b{}\b["`]?\s*\.\s*["`]?(\w+)"#, regex::escape(table))).ok().and_then(|used| used.captures(statement).map(|caps| caps[1].to_string()));
            (ErrorKind::ER_BAD_FIELD_ERROR, format!("Unknown column '{table}.{}' in 'field list'", column.unwrap_or_default()))
        }),
        "42601" if error.message.starts_with("zero-length delimited identifier") => Some((ErrorKind::ER_BAD_FIELD_ERROR, "Unknown column '' in 'field list'".to_string())),
        "42P01" => error.quoted(0).map(|name| match words.starts_with("DROP") {
            true => (ErrorKind::ER_BAD_TABLE_ERROR, format!("Unknown table '{}'", qualified(name))),
            false => (ErrorKind::ER_NO_SUCH_TABLE, format!("Table '{}' doesn't exist", qualified(name))),
        }),
        "42703" => {
            let name = error.quoted(0).or_else(|| error.message.strip_prefix("column ")?.split(' ').next());
            name.map(|name| (kind, format!("Unknown column '{name}' in 'field list'")))
        }
        "42702" => error.quoted(0).map(|name| (ErrorKind::ER_NON_UNIQ_ERROR, format!("Column '{name}' in field list is ambiguous"))),
        "42701" => error.quoted(0).map(|name| (kind, format!("Duplicate column name '{name}'"))),
        "42P07" => error.quoted(0).map(|name| {
            let index = words.starts_with("ALTER") || (words.starts_with("CREATE") && words.split_whitespace().take(3).any(|word| word == "INDEX"));
            match index {
                true => (ErrorKind::ER_DUP_KEYNAME, format!("Duplicate key name '{name}'")),
                false => (kind, format!("Table '{name}' already exists")),
            }
        }),
        "42P16" if error.message.contains("primary key") => Some((kind, "Multiple primary key defined".to_string())),
        "42704" if error.message.starts_with("type ") => error.quoted(0).map(|name| (ErrorKind::ER_PARSE_ERROR, format!("Unknown data type: '{name}'"))),
        "42704" => error.quoted(0).map(|name| (kind, format!("Can't DROP '{name}'; check that column/key exists"))),
        "42883" if error.message.starts_with("function ") => {
            let name = error.message["function ".len()..].split('(').next().unwrap_or_default();
            Some((ErrorKind::ER_SP_DOES_NOT_EXIST, format!("FUNCTION {} does not exist", qualified(name))))
        }
        "42803" => Some((ErrorKind::ER_WRONG_FIELD_WITH_GROUP, error.message.to_string())),
        "42601" if error.message.starts_with("INSERT has more") => Some((ErrorKind::ER_WRONG_VALUE_COUNT_ON_ROW, "Column count doesn't match value count at row 1".to_string())),
        "42601" => Some((kind, syntax_error(error.message))),
        "23505" => {
            // Key (a, b)=(1, x) already exists.
            let values = error.field("detail").and_then(|detail| detail.split_once(")=(")).map(|(_, rest)| rest.strip_suffix(") already exists.").unwrap_or(rest).replace(", ", "-"));
            let table = error.field("table").unwrap_or_default();
            let name = error.field("index").or(error.field("constraint")).unwrap_or_default();
            let name = if mysql8 { format!("{table}.{name}") } else { name.to_string() };
            Some((kind, format!("Duplicate entry '{}' for key '{name}'", values.unwrap_or_default())))
        }
        "23503" if error.message.starts_with("update or delete") => {
            Some((ErrorKind::ER_ROW_IS_REFERENCED_2, format!("Cannot delete or update a parent row: {}", constraint())))
        }
        "23503" => Some((kind, format!("Cannot add or update a child row: {}", constraint()))),
        "23502" => error.quoted(0).map(|name| (kind, format!("Column '{name}' cannot be null"))),
        "22001" => Some((kind, format!("Data too long for column at row 1 ({})", error.message))),
        "22003" => Some((ErrorKind::ER_WARN_DATA_OUT_OF_RANGE, format!("Out of range value for column at row 1 ({})", error.message))),
        "22P02" => error.message.strip_prefix("invalid input syntax for type ").and_then(|rest| rest.split_once(": ")).map(|(name, value)| {
            (ErrorKind::ER_TRUNCATED_WRONG_VALUE_FOR_FIELD, format!("Incorrect {name} value: '{}'", value.trim_matches('"')))
        }),
        "22021" => Some((ErrorKind::ER_TRUNCATED_WRONG_VALUE_FOR_FIELD, format!("Incorrect string value ({}); PostgreSQL's text cannot hold it, a BLOB can", error.message))),
        "22007" | "22008" => error.message.split_once(": ").map(|(_, value)| (ErrorKind::ER_TRUNCATED_WRONG_VALUE, format!("Incorrect datetime value: '{}'", value.trim_matches('"')))),
        "21000" if error.message.contains("more than one row") => Some((ErrorKind::ER_SUBQUERY_NO_1_ROW, "Subquery returns more than 1 row".to_string())),
        "25006" => Some((ErrorKind::ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION, "Cannot execute statement in a READ ONLY transaction".to_string())),
        "40001" | "40P01" => Some((kind, "Deadlock found when trying to get lock; try restarting transaction".to_string())),
        "55P03" => Some((ErrorKind::ER_LOCK_WAIT_TIMEOUT, "Lock wait timeout exceeded; try restarting transaction".to_string())),
        _ => None,
    };
    translated.unwrap_or_else(|| (kind, raw.replacen("execution error: statement failed: ", "", 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(raw: &str, statement: &str) -> (u16, String) {
        let (kind, message) = translate(ErrorKind::ER_UNKNOWN_ERROR, &format!("execution error: statement failed: {raw}"), statement, Some("shop"), false);
        (kind as u16, message)
    }

    #[test]
    fn says_what_mysql_would() {
        assert_eq!(message("[42P01] relation \"t\" does not exist", "SELECT * FROM t"), (1146, "Table 'shop.t' doesn't exist".into()));
        assert_eq!(message("[42P01] table \"t\" does not exist", "DROP TABLE t"), (1051, "Unknown table 'shop.t'".into()));
        assert_eq!(message("[42703] column t.x does not exist", "SELECT t.x FROM t").1, "Unknown column 't.x' in 'field list'");
        assert_eq!(
            message("[23505] duplicate key value violates unique constraint \"t_k\" | detail: Key (a, b)=(1, x) already exists. | schema: shop | table: t | constraint: t_k | index: K", "INSERT INTO t").1,
            "Duplicate entry '1-x' for key 'K'"
        );
        assert_eq!(message("[42P07] relation \"i\" already exists", "CREATE UNIQUE INDEX i ON t (a)"), (1061, "Duplicate key name 'i'".into()));
        assert_eq!(message("[XX000] something else", "SELECT 1").1, "[XX000] something else");
    }
}
