//! Administrative statements that applications, drivers and tools expect an answer to:
//! `SHOW ENGINES`, `SHOW PROCESSLIST`, `SHOW TRIGGERS`, `SHOW WARNINGS` and the like.
//!
//! What has a counterpart is read from the views in `mysql_catalog.sql`. What cannot
//! exist behind this middleware, such as stored procedures, is reported as empty, which
//! is also what a MySQL server without any would say.

use std::sync::OnceLock;

use regex::Regex;

use crate::{ddl::quote_show_columns, session::Session};

pub enum Answer {
    /// A query in PostgreSQL's dialect.
    Query(String),
    /// Nothing to do, successfully.
    Done,
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Columns, which one LIKE applies to, and the view behind them if there is one.
struct Listing {
    pattern: &'static str,
    columns: &'static [(&'static str, &'static str)],
    like: &'static str,
    /// Which column `FROM database` applies to.
    source: &'static str,
}

const LISTINGS: &[Listing] = &[
    Listing {
        pattern: r"(?:STORAGE\s+)?ENGINES",
        columns: &[("Engine", "engine"), ("Support", "support"), ("Comment", "comment"), ("Transactions", "transactions"), ("XA", "xa"), ("Savepoints", "savepoints")],
        like: "Engine",
        source: "mysql2pg.engines",
    },
    Listing {
        pattern: "PLUGINS",
        columns: &[("Name", "plugin_name"), ("Status", "plugin_status"), ("Type", "plugin_type"), ("Library", "plugin_library"), ("License", "plugin_license")],
        like: "Name",
        source: "mysql2pg.plugins",
    },
    Listing {
        pattern: r"(?:FULL\s+)?PROCESSLIST",
        columns: &[("Id", "id"), ("User", "\"user\""), ("Host", "host"), ("db", "db"), ("Command", "command"), ("Time", "time"), ("State", "state"), ("Info", "info")],
        like: "Id",
        source: "mysql2pg.processlist",
    },
    Listing {
        pattern: r"(?:FULL\s+)?TRIGGERS",
        columns: &[
            ("Trigger", "NULL::text"), ("Event", "NULL::text"), ("Table", "NULL::text"), ("Statement", "NULL::text"), ("Timing", "NULL::text"), ("Created", "NULL::text"),
            ("sql_mode", "NULL::text"), ("Definer", "NULL::text"), ("character_set_client", "NULL::text"), ("collation_connection", "NULL::text"), ("Database Collation", "NULL::text"),
        ],
        like: "Table",
        source: "",
    },
    Listing {
        pattern: "EVENTS",
        columns: &[
            ("Db", "NULL::text"), ("Name", "NULL::text"), ("Definer", "NULL::text"), ("Time zone", "NULL::text"), ("Type", "NULL::text"), ("Execute at", "NULL::text"),
            ("Interval value", "NULL::text"), ("Interval field", "NULL::text"), ("Starts", "NULL::text"), ("Ends", "NULL::text"), ("Status", "NULL::text"), ("Originator", "NULL::bigint"),
            ("character_set_client", "NULL::text"), ("collation_connection", "NULL::text"), ("Database Collation", "NULL::text"),
        ],
        like: "Name",
        source: "",
    },
    Listing {
        pattern: r"(?:PROCEDURE|FUNCTION|PACKAGE(?:\s+BODY)?)\s+STATUS",
        columns: &[
            ("Db", "NULL::text"), ("Name", "NULL::text"), ("Type", "NULL::text"), ("Definer", "NULL::text"), ("Modified", "NULL::text"), ("Created", "NULL::text"),
            ("Security_type", "NULL::text"), ("Comment", "NULL::text"), ("character_set_client", "NULL::text"), ("collation_connection", "NULL::text"), ("Database Collation", "NULL::text"),
        ],
        like: "Name",
        source: "",
    },
    Listing {
        pattern: r"OPEN\s+TABLES",
        columns: &[("Database", "NULL::text"), ("Table", "NULL::text"), ("In_use", "NULL::bigint"), ("Name_locked", "NULL::bigint")],
        like: "Table",
        source: "",
    },
    Listing { pattern: r"(?:MASTER|BINARY\s+LOG)\s+STATUS", columns: &[("File", "NULL::text"), ("Position", "NULL::bigint"), ("Binlog_Do_DB", "NULL::text"), ("Binlog_Ignore_DB", "NULL::text")], like: "File", source: "" },
    Listing { pattern: r"(?:ALL\s+)?(?:SLAVES?|REPLICAS?)\s+STATUS", columns: &[("Slave_IO_State", "NULL::text"), ("Master_Host", "NULL::text")], like: "Master_Host", source: "" },
    Listing { pattern: r"(?:BINARY|MASTER)\s+LOGS", columns: &[("Log_name", "NULL::text"), ("File_size", "NULL::bigint")], like: "Log_name", source: "" },
    Listing { pattern: "PROFILES", columns: &[("Query_ID", "NULL::bigint"), ("Duration", "NULL::numeric"), ("Query", "NULL::text")], like: "Query", source: "" },
];

/// The answer to an administrative statement, or `None` if it is something else.
pub fn answer(sql: &str, session: &Session) -> Option<Answer> {
    static LISTING_PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    static DIAGNOSTICS: OnceLock<Regex> = OnceLock::new();
    static CREATE: OnceLock<Regex> = OnceLock::new();
    static MAINTENANCE: OnceLock<Regex> = OnceLock::new();

    let maintenance = MAINTENANCE.get_or_init(|| Regex::new(r"(?i)^(?:FLUSH|RESET\s+QUERY\s+CACHE)\b").expect("valid FLUSH regex"));
    if maintenance.is_match(sql) {
        // Caches and logs are PostgreSQL's business.
        return Some(Answer::Done);
    }
    if !sql.get(..4).is_some_and(|word| word.eq_ignore_ascii_case("SHOW")) {
        return None;
    }

    let diagnostics = DIAGNOSTICS.get_or_init(|| Regex::new(r"(?i)^SHOW\s+(COUNT\s*\(\s*\*\s*\)\s+)?(WARNINGS|ERRORS)(?:\s+LIMIT\s.*)?$").expect("valid diagnostics regex"));
    if let Some(caps) = diagnostics.captures(sql) {
        if caps.get(1).is_some() {
            let label = if caps[2].eq_ignore_ascii_case("ERRORS") { "error_count" } else { "warning_count" };
            return Some(Answer::Query(format!("SELECT {}::bigint AS \"@@session.{label}\"", session.last_error.is_some() as u8)));
        }
        let (code, message) = session.last_error.clone().unwrap_or_default();
        return Some(Answer::Query(format!(
            "SELECT 'Error'::text AS \"Level\", {code}::integer AS \"Code\", {}::text AS \"Message\" WHERE {}",
            literal(&message),
            session.last_error.is_some()
        )));
    }

    if Regex::new(r"(?i)^SHOW\s+GRANTS\b").is_ok_and(|r| r.is_match(sql)) {
        return Some(Answer::Query("SELECT 'GRANT ALL PRIVILEGES ON *.* TO `root`@`%` WITH GRANT OPTION'::text AS \"Grants for root@%\"".to_string()));
    }

    let create = CREATE.get_or_init(|| {
        Regex::new(r"(?i)^SHOW\s+CREATE\s+(DATABASE|SCHEMA|VIEW)\s+(IF\s+NOT\s+EXISTS\s+)?(?:`([^`]+)`|([\w$]+))(?:\s*\.\s*(?:`([^`]+)`|([\w$]+)))?$").expect("valid SHOW CREATE regex")
    });
    if let Some(caps) = create.captures(sql) {
        let first = caps.get(3).or(caps.get(4))?.as_str();
        let second = caps.get(5).or(caps.get(6)).map(|m| m.as_str());
        if caps[1].eq_ignore_ascii_case("VIEW") {
            let (schema, name) = match second {
                Some(name) => (literal(first), name),
                None => ("NULL".to_string(), first),
            };
            return Some(Answer::Query(format!(
                "SELECT {}::text AS \"View\", public.mw_show_create_view(public.mw_table({schema}, {})) AS \"Create View\", 'utf8mb4'::text AS character_set_client, 'utf8mb4_general_ci'::text AS collation_connection",
                literal(name),
                literal(name)
            )));
        }
        let guard = if caps.get(2).is_some() { "/*!32312 IF NOT EXISTS*/ " } else { "" };
        let statement = format!("CREATE DATABASE {guard}`{first}` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci */");
        return Some(Answer::Query(format!("SELECT {}::text AS \"Database\", {}::text AS \"Create Database\"", literal(first), literal(&statement))));
    }

    let patterns = LISTING_PATTERNS.get_or_init(|| {
        LISTINGS
            .iter()
            .map(|listing| {
                Regex::new(&format!(r"(?is)^SHOW\s+{}(?:\s+(?:FROM|IN)\s+[`\w$]+)?(?:\s+LIKE\s+('(?:[^']|'')*'))?(?:\s+WHERE\s+(.+))?$", listing.pattern)).expect("valid SHOW regex")
            })
            .collect()
    });
    let (listing, caps) = LISTINGS.iter().zip(patterns).find_map(|(listing, pattern)| pattern.captures(sql).map(|caps| (listing, caps)))?;
    let columns = listing.columns.iter().map(|(name, expr)| format!("{expr} AS \"{name}\"")).collect::<Vec<_>>().join(", ");
    let source = if listing.source.is_empty() { "WHERE false".to_string() } else { format!("FROM {}", listing.source) };
    let mut filters = Vec::new();
    if let Some(pattern) = caps.get(1) {
        filters.push(format!("\"{}\"::text ILIKE {}", listing.like, pattern.as_str()));
    }
    if let Some(filter) = caps.get(2) {
        filters.push(quote_show_columns(filter.as_str(), &listing.columns.iter().map(|(name, _)| *name).collect::<Vec<_>>()));
    }
    let filter = if filters.is_empty() { String::new() } else { format!(" WHERE {}", filters.join(" AND ")) };
    Some(Answer::Query(format!("SELECT * FROM (SELECT {columns} {source}) AS listing{filter}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(sql: &str) -> Option<String> {
        match answer(sql, &Session::new(1, "8".into(), String::new()))? {
            Answer::Query(sql) => Some(sql),
            Answer::Done => Some("done".to_string()),
        }
    }

    #[test]
    fn answers_administrative_statements_only() {
        assert!(query("SHOW ENGINES").unwrap().contains("FROM mysql2pg.engines"));
        assert!(query("show function status where Db = 'x'").unwrap().ends_with("WHERE \"Db\" = 'x'"));
        assert!(query("SHOW TRIGGERS FROM `app` LIKE 'a%'").unwrap().ends_with("WHERE \"Table\"::text ILIKE 'a%'"));
        assert!(query("SHOW CREATE DATABASE IF NOT EXISTS `app`").unwrap().contains("IF NOT EXISTS*/ `app`"));
        assert_eq!(query("FLUSH TABLES").as_deref(), Some("done"));
        assert!(query("SHOW TABLES").is_none());
        assert!(query("SELECT 1").is_none());
    }
}
