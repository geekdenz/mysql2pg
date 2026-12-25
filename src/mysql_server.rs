use std::{
    collections::{HashMap, HashSet},
    io,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, LazyLock, Mutex,
    },
};

use async_trait::async_trait;
use opensrv_mysql::{
    AsyncMysqlIntermediary, AsyncMysqlShim, Column, ColumnFlags, ColumnType, ErrorKind, InitWriter,
    StatusFlags,
    IntermediaryOptions, OkResponse, ParamParser, QueryResultWriter, StatementMetaWriter,
    ValueInner,
};
use regex::Regex;
use tokio::{io::split, net::TcpListener};

use crate::{
    charset::Charset,
    config::{AppConfig, TranslatorConfig},
    error::MiddlewareError,
    executor::{transaction_state_change, ColumnKind, FieldValue, PgParam, PostgresExecutor, QueryResult, SessionPostgresExecutor},
    session::{expression_label, parse_set, plain_value, quote_literal, select_item_sources, skip_opaque, Assignment, Session},
    translator::{count_without_limit, translate_sql, ResultLabel, TranslationResult},
};

#[derive(Debug)]
pub enum MySqlServerError {
    Io(io::Error),
    Middleware(MiddlewareError),
}

impl std::fmt::Display for MySqlServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::Middleware(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for MySqlServerError {}

impl From<io::Error> for MySqlServerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<MiddlewareError> for MySqlServerError {
    fn from(value: MiddlewareError) -> Self {
        Self::Middleware(value)
    }
}

#[derive(Clone)]
pub struct MySqlFrontendFactory {
    config: Arc<AppConfig>,
    connection_string: String,
}

impl MySqlFrontendFactory {
    pub fn new(config: Arc<AppConfig>, connection_string: String) -> Self {
        Self { config, connection_string }
    }

    fn connection_backend(&self) -> MySqlBackend {
        MySqlBackend {
            config: self.config.clone(),
            executor: Arc::new(SessionPostgresExecutor::new(self.connection_string.clone())),
            next_statement_id: 1,
            prepared: HashMap::new(),
            multi_statements: false,
            session: Session::new(
                NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed),
                MYSQL_COMPAT_VERSION.clone(),
                MYSQL_COMPAT_VERSION_COMMENT.clone(),
            ),
        }
    }
}

static NEXT_CONNECTION_ID: AtomicU32 = AtomicU32::new(9);
static KILLED_CONNECTION_IDS: LazyLock<Mutex<HashSet<u32>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// The server version reported to clients.
///
/// Applications gate features on this, and they do not all want the same answer:
/// Matomo and SilverStripe expect MariaDB, while Ghost requires MySQL 8 and
/// refuses to run against MariaDB at all. Overridable per deployment with
/// MW_MYSQL_SERVER_VERSION.
static MYSQL_COMPAT_VERSION: LazyLock<String> = LazyLock::new(|| {
    std::env::var("MW_MYSQL_SERVER_VERSION")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "11.8.7-MariaDB-ubu2404".to_string())
});

static MYSQL_COMPAT_VERSION_COMMENT: LazyLock<String> = LazyLock::new(|| {
    std::env::var("MW_MYSQL_SERVER_VERSION_COMMENT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            if MYSQL_COMPAT_VERSION.contains("MariaDB") {
                "MariaDB Server".to_string()
            } else {
                "MySQL Community Server - GPL".to_string()
            }
        })
});
static PG_SQLSTATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[([0-9A-Z]{5})\]").unwrap());

/// Maps a PostgreSQL SQLSTATE (bracketed by `format_pg_error` in executor.rs, e.g.
/// `[23505] duplicate key value ...`) to the matching MySQL error code. Without
/// this, every execution error was reported to the client as the generic
/// ER_UNKNOWN_ERROR (1105), which breaks MySQL client code that branches on
/// specific error codes — for example Matomo's `Sequence` helper, which expects a
/// duplicate-key error (MySQL 1062) to retry as an UPDATE instead of surfacing a
/// fatal error.
fn mysql_error_kind_for_message(msg: &str) -> ErrorKind {
    let Some(caps) = PG_SQLSTATE_RE.captures(msg) else {
        return ErrorKind::ER_UNKNOWN_ERROR;
    };
    match &caps[1] {
        "23505" => ErrorKind::ER_DUP_ENTRY,
        "23503" => ErrorKind::ER_NO_REFERENCED_ROW_2,
        "23502" => ErrorKind::ER_BAD_NULL_ERROR,
        "42601" => ErrorKind::ER_PARSE_ERROR,
        "22001" => ErrorKind::ER_DATA_TOO_LONG,
        "40001" | "40P01" => ErrorKind::ER_LOCK_DEADLOCK,
        "57014" => ErrorKind::ER_QUERY_INTERRUPTED,
        // DDL errors. Migration tools routinely attempt a statement and decide
        // from the error code whether it was already applied, so these have to
        // arrive as the code the client expects rather than a generic failure.
        "42P16" if msg.to_ascii_lowercase().contains("primary key") => {
            ErrorKind::ER_MULTIPLE_PRI_KEY
        }
        "42P07" => ErrorKind::ER_TABLE_EXISTS_ERROR,
        "42701" => ErrorKind::ER_DUP_FIELDNAME,
        "42P01" => ErrorKind::ER_NO_SUCH_TABLE,
        "42703" => ErrorKind::ER_BAD_FIELD_ERROR,
        "42704" => ErrorKind::ER_CANT_DROP_FIELD_OR_KEY,
        _ => ErrorKind::ER_UNKNOWN_ERROR,
    }
}
pub async fn serve_mysql(factory: MySqlFrontendFactory, bind_addr: String) -> anyhow::Result<()> {
    let listener = TcpListener::bind(&bind_addr).await?;
    tracing::info!("mysql-compatible frontend listening on {}", bind_addr);

    loop {
        let (socket, peer_addr) = listener.accept().await?;
        // MySQL clients (and MySQL server itself) issue many small, sequential
        // request/response packets per query. Without TCP_NODELAY, Nagle's
        // algorithm on this socket interacting with the client's delayed ACKs adds
        // ~40ms per round trip, which compounds badly for tracking requests that
        // run dozens of sequential queries (multi-second requests instead of
        // sub-second ones).
        if let Err(err) = socket.set_nodelay(true) {
            tracing::warn!("failed to set TCP_NODELAY for {}: {}", peer_addr, err);
        }
        let backend = factory.connection_backend();
        tokio::spawn(async move {
            let (reader, writer) = split(socket);
            if let Err(err) = AsyncMysqlIntermediary::run_with_options(
                backend,
                reader,
                writer,
                &IntermediaryOptions {
                    process_use_statement_on_query: true,
                    reject_connection_on_dbname_absence: false,
                },
            )
            .await
            {
                tracing::warn!("mysql frontend connection {} failed: {}", peer_addr, err);
            }
        });
    }
}

struct PreparedStatement {
    sql: String,
    param_count: usize,
}

struct MySqlBackend {
    config: Arc<AppConfig>,
    executor: Arc<dyn PostgresExecutor>,
    next_statement_id: u32,
    prepared: HashMap<u32, PreparedStatement>,
    session: Session,
    /// Whether the client may send several statements at once.
    multi_statements: bool,
}

/// What a statement produced, for the protocol layer to write.
enum Outcome {
    Done(OkResponse),
    Rows(QueryResult),
}

/// An error as the client sees it.
struct Failed(ErrorKind, String);

/// A result value as it would be written in SQL.
fn sql_literal(value: Option<String>, kind: &ColumnKind) -> String {
    match value {
        None => "NULL".to_string(),
        Some(value) if matches!(kind, ColumnKind::Bool | ColumnKind::Short | ColumnKind::Int | ColumnKind::BigInt | ColumnKind::Double | ColumnKind::Decimal) => value,
        Some(value) => quote_literal(&value),
    }
}

/// Takes `INTO @a, @b` out of a SELECT.
fn split_into_variables(sql: &str) -> Option<(String, Vec<String>)> {
    static INTO: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = INTO.get_or_init(|| regex::Regex::new(r"(?i)^INTO\s+(@[\w$.]+(?:\s*,\s*@[\w$.]+)*)").expect("valid INTO regex"));
    let mut i = 0;
    while i < sql.len() {
        if let Some(end) = crate::session::skip_opaque(sql, i) {
            i = end;
            continue;
        }
        if matches!(sql.as_bytes()[i], b'i' | b'I') && i > 0 && !sql.as_bytes()[i - 1].is_ascii_alphanumeric() && sql.as_bytes()[i - 1] != b'_' {
            if let Some(caps) = pattern.captures(&sql[i..]) {
                let names = caps[1].split(',').map(|n| n.trim().trim_start_matches('@').to_ascii_lowercase()).collect();
                return Some((format!("{} {}", &sql[..i], &sql[i + caps[0].len()..]), names));
            }
        }
        i += 1;
    }
    None
}

impl From<MiddlewareError> for Failed {
    fn from(err: MiddlewareError) -> Self {
        let message = err.to_string();
        let kind = match err {
            MiddlewareError::Parse(_) => ErrorKind::ER_PARSE_ERROR,
            MiddlewareError::Translation(_) if !PG_SQLSTATE_RE.is_match(&message) => ErrorKind::ER_PARSE_ERROR,
            _ => mysql_error_kind_for_message(&message),
        };
        Failed(kind, message)
    }
}

/// First keyword of a statement, upper-cased.
fn first_word(sql: &str) -> String {
    sql.chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_uppercase()
}

impl MySqlBackend {
    /// An OK packet carrying the session's transaction status.
    ///
    /// MySQL clients do not track this themselves: PDO's `inTransaction()` and its
    /// commit/rollback bookkeeping read SERVER_STATUS_IN_TRANS out of the server's
    /// OK packet. Without it, a client sees `beginTransaction()` silently fail to
    /// take effect and then reports "There is no active transaction" on commit.
    fn ok(&self) -> OkResponse {
        let mut status_flags = StatusFlags::empty();
        status_flags.set(StatusFlags::SERVER_STATUS_IN_TRANS, self.session.in_transaction);
        status_flags.set(StatusFlags::SERVER_STATUS_AUTOCOMMIT, self.session.is_on("autocommit"));
        // Clients escape values by this one, so it has to be right.
        status_flags.set(StatusFlags::SERVER_STATUS_NO_BACKSLASH_ESCAPES, self.session.no_backslash_escapes());
        OkResponse { status_flags, ..Default::default() }
    }

    fn done(&self) -> Result<Outcome, Failed> {
        Ok(Outcome::Done(self.ok()))
    }

    fn schema(&self) -> Option<String> {
        self.session.database.clone()
    }

    fn translator_config(&self) -> TranslatorConfig {
        let mut cfg = self.config.translator.clone();
        cfg.ansi_quotes = self.session.ansi_quotes();
        cfg
    }

    /// Runs one statement, from either protocol.
    async fn process(&mut self, sql: &str, params: &[PgParam]) -> Result<Outcome, Failed> {
        let outcome = self.dispatch(sql, params).await.map_err(|failed| self.in_mysql_words(failed, sql));
        self.session.last_error = outcome.as_ref().err().map(|Failed(kind, message)| (*kind as u16, message.clone()));
        outcome
    }

    fn in_mysql_words(&self, Failed(kind, message): Failed, sql: &str) -> Failed {
        let mysql8 = !self.session.version.contains("MariaDB") && self.session.version.starts_with(['8', '9']);
        let (kind, message) = crate::messages::translate(kind, &message, strip_leading_comments(sql), self.session.database.as_deref(), mysql8);
        Failed(kind, message)
    }

    /// Ends whatever the session has going on and forgets its settings.
    async fn reset_session(&mut self) -> Result<(), Failed> {
        if self.session.in_transaction {
            self.executor.execute_sql_in_schema(None, "ROLLBACK").await?;
        }
        self.executor.execute_sql_in_schema(None, "SET TIME ZONE DEFAULT").await?;
        self.executor.execute_sql_in_schema(None, "DISCARD TEMP").await?;
        self.executor.execute_sql_in_schema(None, "SELECT pg_advisory_unlock_all()").await?;
        self.executor.execute_sql_in_schema(None, "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE").await?;
        let fresh = Session::new(self.session.connection_id, self.session.version.clone(), self.session.version_comment.clone());
        let database = std::mem::replace(&mut self.session, fresh).database;
        self.session.database = database;
        self.prepared.clear();
        Ok(())
    }

    async fn dispatch(&mut self, sql: &str, params: &[PgParam]) -> Result<Outcome, Failed> {
        let sql = strip_leading_comments(sql).trim_end_matches(';').trim_end();
        let sql = without_statement_variables(sql);
        if let Some(killed) = parse_kill_connection_id(sql) {
            kill_connection(killed);
            return self.done();
        }
        match crate::show::answer(sql, &self.session) {
            Some(crate::show::Answer::Done) => return self.done(),
            Some(crate::show::Answer::Query(query)) => return Ok(Outcome::Rows(self.executor.execute_sql_in_schema(self.schema().as_deref(), &query).await?)),
            None => {}
        }
        let mut words = sql.split_whitespace();
        let first = first_word(sql);
        let opens = transaction_state_change(sql) == Some(true);
        if self.session.in_transaction && (opens || commits_implicitly(sql)) {
            self.executor.execute_sql_in_schema(self.schema().as_deref(), "COMMIT").await?;
            self.session.in_transaction = false;
        }
        if opens {
            let begin = self.session.begin(sql);
            self.executor.execute_sql_in_schema(self.schema().as_deref(), &begin).await?;
            self.session.in_transaction = true;
            self.session.row_count = 0;
            return self.done();
        }
        let second = words.nth(1).map(str::to_ascii_uppercase).unwrap_or_default();
        match (first.as_str(), second.as_str()) {
            ("SET", _) => return self.set(sql["SET".len()..].trim_start(), params).await,
            ("USE", _) => {
                self.session.database = parse_database_name(&sql["USE".len()..]);
                return self.done();
            }
            ("CREATE", "DATABASE" | "SCHEMA") => {
                if let Some(name) = parse_database_name(after_words(sql, 2)) {
                    self.executor.create_schema(&name).await?;
                }
                return self.done();
            }
            ("DROP", "DATABASE" | "SCHEMA") => {
                if let Some(name) = parse_database_name(after_words(sql, 2)) {
                    self.executor.drop_schema(&name).await?;
                    if self.session.database.as_deref() == Some(name.as_str()) {
                        self.session.database = None;
                    }
                }
                return self.done();
            }
            // Dumps lock each table they restore. PostgreSQL's locks last until the
            // end of a transaction, which would change what the statements after
            // this one do, so these only have MySQL's implicit COMMIT.
            ("LOCK", "TABLES" | "TABLE") | ("UNLOCK", _) => return self.done(),
            ("DO", _) => {
                self.run_translated(&format!("SELECT {}", &sql["DO".len()..]), params).await?;
                return self.done();
            }
            ("SELECT", _) if contains_ignore_case(sql, "into") && sql.contains('@') => {
                if let Some((query, names)) = split_into_variables(sql) {
                    return self.select_into(&query, names, params).await;
                }
            }
            ("PREPARE", _) => return self.prepare_from_sql(sql).await,
            ("EXECUTE", _) => {
                let statement = self.bind_sql_prepared(sql)?;
                return Box::pin(self.process(&statement, &[])).await;
            }
            ("DEALLOCATE", _) | ("DROP", "PREPARE") => {
                self.session.prepared.remove(&words.next().unwrap_or(sql.rsplit(' ').next().unwrap_or_default()).to_ascii_lowercase());
                return self.done();
            }
            ("SHOW", _) if is_isolation_probe(sql) => {
                let value = self.session.variable("transaction_isolation").unwrap_or_default();
                return Ok(Outcome::Rows(text_result(&["Variable_name", "Value"], vec![vec!["transaction_isolation".to_string(), value]])));
            }
            _ => {}
        }

        let transaction_control = transaction_state_change(sql).is_some() || matches!(first.as_str(), "ROLLBACK" | "SAVEPOINT" | "RELEASE");
        if !transaction_control && !commits_implicitly(sql) && !self.session.in_transaction && !self.session.is_on("autocommit") {
            // With autocommit off, any statement opens a transaction.
            let begin = self.session.begin("");
            self.executor.execute_sql_in_schema(self.schema().as_deref(), &begin).await?;
            self.session.in_transaction = true;
        }

        let mut result = self.run_translated(sql, params).await;
        match transaction_state_change(sql) {
            Some(true) => self.session.in_transaction = self.session.in_transaction || result.is_ok(),
            // Even a failed COMMIT ends the transaction.
            Some(false) => self.session.in_transaction = false,
            None => {}
        }
        if let Ok(result) = &mut result {
            if result.last_insert_id > 0 {
                self.session.last_insert_id = result.last_insert_id;
            }
            if result.columns.is_empty() {
                self.session.row_count = result.row_count as i64;
            } else {
                self.session.row_count = -1;
                self.session.found_rows = result.rows.len() as u64;
                if first == "SELECT" && contains_ignore_case(sql, "SQL_CALC_FOUND_ROWS") {
                    self.session.found_rows = self.count_found_rows(sql, params).await.unwrap_or(self.session.found_rows);
                }
            }
        }
        let result = result?;
        if result.columns.is_empty() {
            let info = if first == "UPDATE" { format!("Rows matched: {0}  Changed: {0}  Warnings: 0", result.row_count) } else { String::new() };
            return Ok(Outcome::Done(OkResponse {
                info,
                affected_rows: result.row_count,
                last_insert_id: result.last_insert_id,
                ..self.ok()
            }));
        }
        Ok(Outcome::Rows(result))
    }

    async fn run_translated(&self, sql: &str, params: &[PgParam]) -> Result<QueryResult, Failed> {
        let (mut postgres_sql, labels, relations) = self.translate(sql)?;
        if !params.is_empty() {
            postgres_sql = type_selected_params(&postgres_sql, params);
        }
        tracing::debug!("translated: {postgres_sql}");
        let schema = self.schema();
        self.executor.set_insert_modes(crate::executor::InsertModes { strict: self.session.strict(), zero_generates_key: self.session.zero_generates_key() });
        let mut result = if params.is_empty() {
            self.executor.execute_sql_in_schema(schema.as_deref(), &postgres_sql).await
        } else {
            self.executor.execute_prepared_sql_in_schema(schema.as_deref(), &postgres_sql, params).await
        }
        .inspect_err(|err| tracing::warn!("statement failed: `{postgres_sql}`: {err}"))?;
        self.apply_labels(sql, &labels, &mut result.columns);
        name_origins(&mut result.origins, &relations);
        Ok(result)
    }

    fn translate(&self, sql: &str) -> Result<(String, Vec<ResultLabel>, Vec<(String, String)>), Failed> {
        let expanded = self.session.expand(sql).map_err(|message| Failed(ErrorKind::ER_UNKNOWN_SYSTEM_VARIABLE, message))?;
        let translated = translate_preparable_sql(expanded.as_deref().unwrap_or(sql), &self.translator_config())
            .inspect_err(|err| tracing::warn!("translation failed for `{sql}`: {err}"))?;
        let mut postgres_sql = rewrite_prepare_placeholders_for_postgres(&translated.translated_sql)?;
        // With a filter, the query for the variables is wrapped in another.
        if sql.trim_start().get(..4).is_some_and(|word| word.eq_ignore_ascii_case("show")) && postgres_sql.contains("WITH vars AS (") {
            postgres_sql = self.session.fill_in_variables(&postgres_sql);
        }
        if !self.session.is_on("foreign_key_checks") && postgres_sql.starts_with("DROP TABLE") && !postgres_sql.contains(';') && !postgres_sql.ends_with("CASCADE") {
            // With the checks off, a table can go while others still refer to it.
            postgres_sql.push_str(" CASCADE");
        }
        Ok((postgres_sql, translated.labels, translated.relations))
    }

    /// Replaces PostgreSQL's column names with the ones MySQL would use.
    fn apply_labels(&self, sql: &str, labels: &[ResultLabel], columns: &mut [String]) {
        if let Some(database) = &self.session.database {
            if columns.first().is_some_and(|c| c == "Tables_in_current_schema") {
                columns[0] = format!("Tables_in_{database}");
            }
        }
        let sources = if labels.contains(&ResultLabel::Source) { select_item_sources(sql) } else { Vec::new() };
        let label = |idx: usize| match &labels[idx] {
            ResultLabel::Named(name) => Some(name.clone()),
            ResultLabel::Source if sources.len() == labels.len() => Some(expression_label(sources[idx])),
            _ => None,
        };
        let wildcard = |label: &ResultLabel| *label == ResultLabel::Wildcard;
        let leading = labels.iter().position(wildcard).unwrap_or(labels.len());
        if labels.iter().any(wildcard) && contains_ignore_case(sql, "information_schema") {
            // MySQL's names for these are upper case, and clients read them by name.
            columns.iter_mut().for_each(|column| *column = column.to_ascii_uppercase());
        }
        for idx in 0..leading.min(columns.len()) {
            if let Some(name) = label(idx) {
                columns[idx] = name;
            }
        }
        // Items after the last wildcard are counted from the end.
        if let Some(last) = labels.iter().rposition(wildcard) {
            for back in 1..labels.len() - last {
                if let (Some(column), Some(name)) = (columns.len().checked_sub(back), label(labels.len() - back)) {
                    columns[column] = name;
                }
            }
        }
    }

    async fn count_found_rows(&self, sql: &str, params: &[PgParam]) -> Option<u64> {
        // Placeholders in the dropped LIMIT are the last ones.
        let expanded = self.session.expand(sql).ok()?;
        let count = count_without_limit(expanded.as_deref().unwrap_or(sql))?;
        let used = count_prepare_placeholders(&count).min(params.len());
        let result = self.run_translated(&count, &params[..used]).await.ok()?;
        result.rows.first()?.first()?.as_ref()?.to_lossy_string().parse().ok()
    }

    /// `SET`, for system and user variables alike.
    /// `SELECT ... INTO @a, @b`
    async fn select_into(&mut self, query: &str, names: Vec<String>, params: &[PgParam]) -> Result<Outcome, Failed> {
        let result = self.run_translated(query, params).await?;
        if result.rows.len() > 1 {
            return Err(Failed(ErrorKind::ER_TOO_MANY_ROWS, "Result consisted of more than one row".to_string()));
        }
        if let Some(row) = result.rows.first() {
            if row.len() != names.len() {
                return Err(Failed(ErrorKind::ER_WRONG_NUMBER_OF_COLUMNS_IN_SELECT, "The used SELECT statements have a different number of columns".to_string()));
            }
            for ((name, value), kind) in names.into_iter().zip(row).zip(&result.column_kinds) {
                self.session.user_variables.insert(name, sql_literal(value.as_ref().map(|v| v.to_lossy_string()), kind));
            }
        }
        self.done()
    }

    async fn set(&mut self, body: &str, params: &[PgParam]) -> Result<Outcome, Failed> {
        let body = inline_params(body, params);
        for assignment in parse_set(&body) {
            match assignment {
                Assignment::User { name, value } => {
                    let value = self.evaluate(value).await?;
                    self.session.user_variables.insert(name, value);
                }
                Assignment::System { name, global, value } => {
                    let value = match plain_value(value) {
                        Some(value) => value.to_string(),
                        None => literal_value(&self.evaluate(value).await?),
                    };
                    self.set_system_variable(name, global, &value).await?;
                }
                Assignment::Names { charset, collation } => self.set_names(charset, collation)?,
                Assignment::Transaction { scope: None, modes } => {
                    self.session.next_transaction = format!("{} {modes}", self.session.next_transaction);
                }
                Assignment::Transaction { scope: Some("GLOBAL"), .. } => {}
                Assignment::Transaction { modes, .. } => {
                    for mode in modes.split(',') {
                        let words = mode.split_whitespace().map(str::to_ascii_uppercase).collect::<Vec<_>>();
                        match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
                            ["ISOLATION", "LEVEL", level @ ..] => self.session.set_variable("transaction_isolation", &level.join("-")),
                            ["READ", access] => {
                                self.session.set_variable("transaction_read_only", if *access == "ONLY" { "1" } else { "0" });
                                // Also for statements outside of a transaction.
                                let access = if *access == "ONLY" { "ONLY" } else { "WRITE" };
                                self.executor.execute_sql_in_schema(None, &format!("SET SESSION CHARACTERISTICS AS TRANSACTION READ {access}")).await?;
                            }
                            _ => {}
                        }
                    }
                }
                Assignment::Ignored => {}
            }
        }
        self.done()
    }

    async fn set_system_variable(&mut self, name: &str, global: bool, value: &str) -> Result<(), Failed> {
        let was_on = self.session.is_on(name);
        if !global {
            self.session.set_variable(name, value);
        }
        match name.to_ascii_lowercase().as_str() {
            "autocommit" if !was_on && self.session.is_on("autocommit") && self.session.in_transaction => {
                // Turning autocommit back on commits what is pending.
                self.executor.execute_sql_in_schema(self.schema().as_deref(), "COMMIT").await?;
                self.session.in_transaction = false;
            }
            "time_zone" => {
                let zone = match value {
                    v if v.eq_ignore_ascii_case("SYSTEM") || v.eq_ignore_ascii_case("DEFAULT") => "DEFAULT".to_string(),
                    // As a string, PostgreSQL reads an offset with the opposite sign.
                    v if v.starts_with(['+', '-']) => format!("INTERVAL '{}' HOUR TO MINUTE", v.replace('\'', "")),
                    v => format!("'{}'", v.replace('\'', "''")),
                };
                self.executor
                    .execute_sql_in_schema(self.schema().as_deref(), &format!("SET TIME ZONE {zone}"))
                    .await
                    .map_err(|_| Failed(ErrorKind::ER_UNKNOWN_TIME_ZONE, format!("Unknown or incorrect time zone: '{value}'")))?;
            }
            _ => {}
        }
        Ok(())
    }

    fn set_names(&mut self, name: &str, collation: Option<&str>) -> Result<(), Failed> {
        let charset = if name.eq_ignore_ascii_case("DEFAULT") { "utf8mb4" } else { name };
        let Some(charset) = Charset::named(charset) else {
            return Err(Failed(ErrorKind::ER_UNKNOWN_CHARACTER_SET, format!("Unknown character set: '{name}'")));
        };
        let Some(collation) = collation_for(charset, collation) else {
            return Err(Failed(ErrorKind::ER_COLLATION_CHARSET_MISMATCH, format!("COLLATION '{}' is not valid for CHARACTER SET '{}'", collation.unwrap_or_default(), charset.name)));
        };
        self.session.set_names(charset, &collation);
        Ok(())
    }

    fn modes(&self) -> crate::charset::Modes {
        crate::charset::Modes { ansi_quotes: self.session.ansi_quotes(), no_backslash_escapes: self.session.no_backslash_escapes() }
    }

    /// The value of a MySQL expression, as a SQL literal.
    async fn evaluate(&self, expr: &str) -> Result<String, Failed> {
        if expr.parse::<i64>().is_ok() || expr.eq_ignore_ascii_case("NULL") {
            return Ok(expr.to_string());
        }
        let result = self.run_translated(&format!("SELECT {expr}"), &[]).await?;
        let value = result.rows.first().and_then(|row| row.first()).and_then(Option::as_ref);
        Ok(match result.column_kinds.first() {
            Some(kind) => sql_literal(value.map(|v| v.to_lossy_string()), kind),
            None => "NULL".to_string(),
        })
    }

    /// `PREPARE name FROM 'sql' | @variable`
    async fn prepare_from_sql(&mut self, sql: &str) -> Result<Outcome, Failed> {
        let rest = sql["PREPARE".len()..].trim_start();
        let (name, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let source = rest.trim_start();
        let source = source.get("FROM".len()..).filter(|_| first_word(source) == "FROM").unwrap_or_default().trim();
        let text = match plain_value(source).filter(|_| source.starts_with(['\'', '"'])) {
            Some(text) => {
                let quote = &source[..1];
                text.replace(&quote.repeat(2), quote)
            }
            None => self.session.with_escapes(&literal_value(&self.evaluate(source).await?)).into_owned(),
        };
        // An invalid statement is reported here, not when it is executed.
        self.translate(&text)?;
        self.session.prepared.insert(name.to_ascii_lowercase(), text);
        self.done()
    }

    /// `EXECUTE name [USING @a, @b]`, with the variables put in place of the `?`s.
    fn bind_sql_prepared(&self, sql: &str) -> Result<String, Failed> {
        let mut words = sql.split_whitespace().skip(1);
        let name = words.next().unwrap_or_default().to_ascii_lowercase();
        let statement = self.session.prepared.get(&name).ok_or_else(|| {
            Failed(ErrorKind::ER_UNKNOWN_STMT_HANDLER, format!("Unknown prepared statement handler ({name}) given to EXECUTE"))
        })?;
        let values = words
            .skip(1)
            .collect::<Vec<_>>()
            .join(" ")
            .split(',')
            .map(|variable| variable.trim().trim_start_matches('@').to_ascii_lowercase())
            .filter(|variable| !variable.is_empty())
            .map(|variable| self.session.user_variables.get(&variable).cloned().unwrap_or_else(|| "NULL".to_string()))
            .collect::<Vec<_>>();
        if values.len() != count_prepare_placeholders(statement) {
            return Err(Failed(ErrorKind::ER_WRONG_ARGUMENTS, "Incorrect arguments to EXECUTE".to_string()));
        }
        Ok(scan_prepare_placeholders(statement, |index| values.get(index - 1).cloned().unwrap_or_default()))
    }

    /// Result columns to announce when a statement is prepared.
    async fn describe(&self, sql: &str) -> Vec<String> {
        if !matches!(first_word(sql.trim_start_matches(['(', ' '])).as_str(), "SELECT" | "SHOW" | "DESC" | "DESCRIBE" | "WITH" | "EXPLAIN" | "CHECK" | "ANALYZE" | "OPTIMIZE" | "VALUES") {
            return Vec::new();
        }
        if is_isolation_probe(sql) {
            return vec!["Variable_name".to_string(), "Value".to_string()];
        }
        let Ok((postgres_sql, labels, _)) = self.translate(sql) else { return Vec::new() };
        let known = !labels.is_empty() && !labels.contains(&ResultLabel::Wildcard);
        let mut columns = if known {
            vec![String::new(); labels.len()]
        } else {
            match self.executor.describe_prepared_sql_in_schema(self.schema().as_deref(), &postgres_sql).await {
                Ok(columns) => columns,
                Err(err) => {
                    tracing::warn!("describe failed for `{postgres_sql}`: {err}");
                    return Vec::new();
                }
            }
        };
        self.apply_labels(sql, &labels, &mut columns);
        columns
    }
}

/// Puts the aliases of the statement in place of the names of its tables.
fn name_origins(origins: &mut [Option<crate::executor::Origin>], relations: &[(String, String)]) {
    // A table joined to itself: once its columns repeat, they are the next alias's.
    let mut seen: HashMap<String, (usize, HashSet<i16>)> = HashMap::new();
    for origin in origins.iter_mut().flatten() {
        let aliases = relations.iter().filter(|(_, name)| name.eq_ignore_ascii_case(&origin.table)).map(|(alias, _)| alias).collect::<Vec<_>>();
        let (nth, numbers) = seen.entry(origin.table.clone()).or_default();
        if !numbers.insert(origin.number) && *nth + 1 < aliases.len() {
            *nth += 1;
            *numbers = HashSet::from([origin.number]);
        }
        if let Some(alias) = aliases.get(*nth) {
            origin.table = alias.to_string();
        }
    }
}

/// Bound parameters as literals, for statements handled without PostgreSQL.
fn inline_params(sql: &str, params: &[PgParam]) -> String {
    if params.is_empty() {
        return sql.to_string();
    }
    scan_prepare_placeholders(sql, |index| match params.get(index - 1) {
        // Strings arrive as bytes, so this is a number or a date.
        Some(PgParam::Text(value)) if value.parse::<f64>().is_ok() => value.clone(),
        Some(PgParam::Text(value)) => quote_literal(value),
        Some(PgParam::Bytes(value)) => quote_literal(&String::from_utf8_lossy(value)),
        _ => "NULL".to_string(),
    })
}

/// The value behind a literal produced by [`quote_literal`] or a number.
fn literal_value(literal: &str) -> String {
    match literal.strip_prefix('\'').and_then(|l| l.strip_suffix('\'')) {
        Some(inner) => inner.replace("''", "'").replace("\\\\", "\\"),
        None => literal.to_string(),
    }
}

/// Clients put tracing comments in front of a statement. `/*! ... */` is not one: it
/// holds SQL that MySQL runs.
fn strip_leading_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    while !rest.is_empty() && !rest.starts_with("/*!") && !rest.starts_with("/*M!") && rest.starts_with(['/', '-', '#']) {
        match skip_opaque(rest, 0) {
            Some(end) if end < rest.len() => rest = rest[end..].trim_start(),
            _ => break,
        }
    }
    rest
}

/// `sql` without its first `count` words.
fn after_words(sql: &str, count: usize) -> &str {
    (0..count).fold(sql.trim_start(), |rest, _| rest.find(char::is_whitespace).map_or("", |end| rest[end..].trim_start()))
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// The statement in `SET STATEMENT max_statement_time=60 FOR SELECT …`. The variables
/// are limits and optimizer settings, which do not change its result.
fn without_statement_variables(sql: &str) -> &str {
    let mut words = sql.split_whitespace();
    if !(words.next().is_some_and(|w| w.eq_ignore_ascii_case("SET")) && words.next().is_some_and(|w| w.eq_ignore_ascii_case("STATEMENT"))) {
        return sql;
    }
    let mut i = 0;
    while i < sql.len() {
        if let Some(end) = skip_opaque(sql, i) {
            i = end;
            continue;
        }
        let bytes = sql.as_bytes();
        if bytes[i].is_ascii_whitespace() && bytes[i + 1..].get(..3).is_some_and(|w| w.eq_ignore_ascii_case(b"FOR")) && bytes.get(i + 4).is_some_and(u8::is_ascii_whitespace) {
            return sql[i + 4..].trim_start();
        }
        i += 1;
    }
    sql
}

/// Statements that end the transaction before they run: DDL, for the most part.
fn commits_implicitly(sql: &str) -> bool {
    let words = sql.split_whitespace().take(3).map(str::to_ascii_uppercase).collect::<Vec<_>>();
    match words.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["CREATE" | "DROP", "TEMPORARY" | "PREPARE", ..] => false,
        ["CREATE" | "DROP" | "ALTER" | "RENAME" | "TRUNCATE" | "GRANT" | "REVOKE" | "ANALYZE" | "OPTIMIZE" | "REPAIR", _, ..] => true,
        ["LOCK", "TABLE" | "TABLES", ..] => true,
        _ => false,
    }
}

fn is_isolation_probe(sql: &str) -> bool {
    let normalized = sql.trim().trim_end_matches(';');
    normalized.eq_ignore_ascii_case("SHOW GLOBAL VARIABLES LIKE 'T%_ISOLATION'") || normalized.eq_ignore_ascii_case("SHOW VARIABLES LIKE 'T%_ISOLATION'")
}

fn text_result(columns: &[&str], rows: Vec<Vec<String>>) -> QueryResult {
    QueryResult {
        columns: columns.iter().map(|c| c.to_string()).collect(),
        column_kinds: vec![ColumnKind::Text; columns.len()],
        decimals: Vec::new(),
        origins: Vec::new(),
        row_count: rows.len() as u64,
        rows: rows.into_iter().map(|row| row.into_iter().map(|v| Some(FieldValue::from_text(v))).collect()).collect(),
        last_insert_id: 0,
    }
}

#[async_trait]
impl<W> AsyncMysqlShim<W> for MySqlBackend
where
    W: tokio::io::AsyncWrite + Send + Unpin,
{
    type Error = MySqlServerError;

    fn version(&self) -> String {
        MYSQL_COMPAT_VERSION.clone()
    }

    fn connect_id(&self) -> u32 {
        self.session.connection_id
    }

    fn on_collation(&mut self, collation: u16) {
        if let Some(charset) = Charset::of_collation(collation) {
            self.session.set_names(charset, Charset::collation_name(collation).unwrap_or(charset.default_collation()));
        }
    }

    fn decode_statement(&self, sql: &[u8]) -> Result<String, String> {
        self.session.client_charset().decode_statement(sql, self.modes())
    }

    fn on_capabilities(&mut self, capabilities: opensrv_mysql::CapabilityFlags) {
        self.multi_statements = capabilities.contains(opensrv_mysql::CapabilityFlags::CLIENT_MULTI_STATEMENTS);
    }

    async fn on_reset_connection<'a>(&'a mut self, database: Option<&'a str>) -> Result<OkResponse, Self::Error>
    where
        W: 'async_trait,
    {
        if let Err(Failed(_, message)) = self.reset_session().await {
            return Err(MySqlServerError::Io(io::Error::other(message)));
        }
        if let Some(database) = database {
            self.session.database = Some(database.to_string());
        }
        Ok(self.ok())
    }

    async fn on_init<'a>(
        &'a mut self,
        schema: &'a str,
        writer: InitWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        self.session.database = Some(schema.trim().to_string()).filter(|s| !s.is_empty());
        writer.ok().await?;
        Ok(())
    }

    async fn on_prepare<'a>(
        &'a mut self,
        query: &'a str,
        info: StatementMetaWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        tracing::info!("mysql prepare: {}", query);
        let sql = strip_leading_comments(&self.session.with_escapes(query)).to_string();
        let first = first_word(&sql);
        let handled_here = matches!(first.as_str(), "SET" | "USE" | "DO" | "PREPARE" | "EXECUTE" | "DEALLOCATE" | "KILL")
            || (matches!(first.as_str(), "CREATE" | "DROP") && parse_database_statement(&sql));
        if !handled_here {
            if let Err(Failed(kind, message)) = self.translate(&sql).map_err(|failed| self.in_mysql_words(failed, &sql)) {
                info.error(kind, message.as_bytes()).await?;
                return Ok(());
            }
        }
        let columns = self.describe(&sql).await.iter().map(|name| make_string_column(name)).collect::<Vec<_>>();
        let param_count = count_prepare_placeholders(&sql);
        let params = (0..param_count).map(|idx| make_param_column(idx + 1)).collect::<Vec<_>>();

        let statement_id = self.next_statement_id;
        self.next_statement_id += 1;
        self.prepared.insert(statement_id, PreparedStatement { sql, param_count });
        info.reply(statement_id, &params, &columns).await?;
        Ok(())
    }

    async fn on_execute<'a>(
        &'a mut self,
        id: u32,
        params: ParamParser<'a>,
        results: QueryResultWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        abort_if_connection_killed(self.session.connection_id)?;
        let Some(statement) = self.prepared.get(&id) else {
            results
                .error(ErrorKind::ER_UNKNOWN_STMT_HANDLER, b"unknown prepared statement id")
                .await?;
            return Ok(());
        };
        let sql = statement.sql.clone();
        let param_count = statement.param_count;
        tracing::info!("mysql execute stmt_id={id}: {sql}");
        let bound = match decode_mysql_params(params, self.session.client_charset()) {
            Ok(bound) if bound.len() == param_count => bound,
            Ok(bound) => {
                let message = format!("prepared statement parameter count mismatch: expected {param_count}, got {}", bound.len());
                results.error(ErrorKind::ER_PARSE_ERROR, message.as_bytes()).await?;
                return Ok(());
            }
            Err(err) => {
                results.error(ErrorKind::ER_PARSE_ERROR, err.to_string().as_bytes()).await?;
                return Ok(());
            }
        };
        let outcome = self.process(&sql, &bound).await;
        self.reply(results, outcome).await
    }

    async fn on_close<'a>(&'a mut self, stmt: u32)
    where
        W: 'async_trait,
    {
        self.prepared.remove(&stmt);
    }

    async fn on_reset<'a>(&'a mut self, _stmt: u32) -> Result<OkResponse, Self::Error>
    where
        W: 'async_trait,
    {
        Ok(self.ok())
    }

    async fn on_query<'a>(
        &'a mut self,
        query: &'a str,
        results: QueryResultWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        abort_if_connection_killed(self.session.connection_id)?;
        tracing::info!("mysql query: {}", query.trim());
        let query = self.session.with_escapes(query);
        let query = query.as_ref();
        let statements = split_statements(query);
        if statements.len() < 2 {
            let outcome = self.process(query, &[]).await;
            return self.reply(results, outcome).await;
        }
        // Running a second statement for a client that never asked for the ability
        // would turn any flaw in how it quotes into a way to append one.
        if !self.multi_statements {
            let near: String = statements[1].chars().take(80).collect();
            let message = format!("You have an error in your SQL syntax; several statements at once were not enabled by the client, near '{near}'");
            return self.reply(results, Err(Failed(ErrorKind::ER_PARSE_ERROR, message))).await;
        }
        let mut results = results;
        for (idx, statement) in statements.iter().enumerate() {
            let outcome = self.process(statement, &[]).await;
            if outcome.is_err() || idx + 1 == statements.len() {
                return self.reply(results, outcome).await;
            }
            results.set_status(self.ok().status_flags);
            let charset = self.session.results_charset();
            results.set_charset(charset.id);
            results = match outcome {
                Ok(Outcome::Done(ok)) => results.complete_one(ok).await?,
                Ok(Outcome::Rows(result)) => write_rows(results, result, charset).await?,
                Err(_) => unreachable!("handled above"),
            };
        }
        Ok(())
    }

    async fn on_query_bytes<'a>(
        &'a mut self,
        query: &'a [u8],
        results: QueryResultWriter<'a, W>,
    ) -> Result<(), Self::Error> {
        match self.session.client_charset().decode_statement(query, self.modes()) {
            Ok(query) => self.on_query(&query, results).await,
            Err(err) => {
                tracing::warn!("mysql query byte decoding failed: {}", err);
                results
                    .error(ErrorKind::ER_PARSE_ERROR, err.to_string().as_bytes())
                    .await?;
                Ok(())
            }
        }
    }
}

impl MySqlBackend {
    async fn reply<W>(&self, mut results: QueryResultWriter<'_, W>, outcome: Result<Outcome, Failed>) -> Result<(), MySqlServerError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        results.set_status(self.ok().status_flags);
        let charset = self.session.results_charset();
        results.set_charset(charset.id);
        match outcome {
            Ok(Outcome::Done(ok)) => results.completed(ok).await?,
            Ok(Outcome::Rows(result)) => write_query_result(results, result, charset).await?,
            Err(Failed(kind, message)) => results.error(kind, &charset.encode(&message)[..]).await?,
        }
        Ok(())
    }
}

/// Splits `SELECT 1; SELECT 2`, but not the body of a stored program.
fn split_statements(sql: &str) -> Vec<&str> {
    let head: Vec<String> = sql.split_whitespace().take(8).map(str::to_ascii_uppercase).collect();
    if head.first().is_some_and(|word| word == "CREATE") && head.iter().any(|word| matches!(word.as_str(), "PROCEDURE" | "FUNCTION" | "TRIGGER" | "EVENT")) {
        return vec![sql];
    }
    let (mut statements, mut from, mut i) = (Vec::new(), 0, 0);
    while i < sql.len() {
        if let Some(end) = skip_opaque(sql, i) {
            i = end;
            continue;
        }
        if sql.as_bytes()[i] == b';' {
            statements.push(&sql[from..i]);
            from = i + 1;
        }
        i += 1;
    }
    statements.push(&sql[from..]);
    statements.retain(|statement| !strip_leading_comments(statement).trim().is_empty());
    statements
}

async fn write_query_result<W>(
    results: QueryResultWriter<'_, W>,
    query_result: QueryResult,
    charset: Charset,
) -> Result<(), MySqlServerError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    write_rows(results, query_result, charset).await?.no_more_results().await?;
    Ok(())
}

async fn write_rows<'a, W>(
    results: QueryResultWriter<'a, W>,
    query_result: QueryResult,
    charset: Charset,
) -> Result<QueryResultWriter<'a, W>, MySqlServerError>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    // Report the real column type where it is known. A client in a language
    // where "0" is truthy - JavaScript, unlike PHP - reads a boolean or integer
    // column wrongly if everything is announced as a string.
    let columns = query_result
        .columns
        .iter()
        .enumerate()
        .map(|(idx, name)| match query_result.column_kinds.get(idx) {
            Some(kind) => make_column(name, mysql_column_type(*kind)),
            None => make_string_column(name),
        })
        .enumerate()
        .map(|(idx, mut column)| {
            column.decimals = query_result.decimals.get(idx).copied().unwrap_or(0);
            if let Some(Some(origin)) = query_result.origins.get(idx) {
                column.table = origin.table.clone();
            }
            if !charset.is_utf8() {
                column.encoded_name = Some(charset.encode(&column.column));
            }
            column
        })
        .collect::<Vec<_>>();

    let mut writer = results.start(&columns).await?;
    for row in &query_result.rows {
        for (idx, value) in row.iter().enumerate() {
            let Some(value) = value else {
                writer.write_col(None::<&[u8]>)?;
                continue;
            };
            // A value has to be written as the type its column was announced as;
            // the protocol writer rejects a byte string for a numeric column.
            // Everything else goes out as bytes, because a BLOB may hold binary
            // that is not valid UTF-8 and the text protocol transmits it verbatim.
            match query_result.column_kinds.get(idx) {
                Some(ColumnKind::Bool | ColumnKind::Short | ColumnKind::Int | ColumnKind::BigInt) => {
                    let text = value.to_lossy_string();
                    match (columns[idx].coltype, text.parse::<i64>()) {
                        (ColumnType::MYSQL_TYPE_SHORT, Ok(number)) => writer.write_col(number as i16)?,
                        (ColumnType::MYSQL_TYPE_LONG, Ok(number)) => writer.write_col(number as i32)?,
                        (_, Ok(number)) => writer.write_col(number)?,
                        (_, Err(_)) => writer.write_col(value.as_bytes())?,
                    }
                }
                Some(ColumnKind::Double) => match value.to_lossy_string().parse::<f64>() {
                    Ok(number) => writer.write_col(number)?,
                    Err(_) => writer.write_col(value.as_bytes())?,
                },
                Some(ColumnKind::Blob) => writer.write_col(value.as_bytes())?,
                _ if charset.is_utf8() => writer.write_col(value.as_bytes())?,
                _ => match std::str::from_utf8(value.as_bytes()) {
                    Ok(text) => writer.write_col(&charset.encode(text)[..])?,
                    Err(_) => writer.write_col(value.as_bytes())?,
                },
            }
        }
        writer.end_row().await?;
    }
    Ok(writer.finish_one().await?)
}

fn make_string_column(name: &str) -> Column {
    make_column(name, ColumnType::MYSQL_TYPE_VAR_STRING)
}

fn make_column(name: &str, coltype: ColumnType) -> Column {
    Column {
        table: String::new(),
        column: name.to_string(),
        encoded_name: None,
        decimals: 0,
        coltype,
        colflags: if coltype == ColumnType::MYSQL_TYPE_BLOB { ColumnFlags::BLOB_FLAG | ColumnFlags::BINARY_FLAG } else { ColumnFlags::empty() },
    }
}

/// The MySQL column type to announce for a result column.
///
/// Values still go out as text, which is what MySQL's text protocol does: the
/// client parses them according to the type declared here.
fn mysql_column_type(kind: ColumnKind) -> ColumnType {
    match kind {
        // Every integer width is announced as LONGLONG: the protocol writer
        // requires the value's Rust type to match the declared type exactly, and
        // one integer type keeps that mapping unambiguous. Clients read it as a
        // number either way, which is the point - a string "0" is truthy in
        // JavaScript, a numeric 0 is not.
        ColumnKind::Short => ColumnType::MYSQL_TYPE_SHORT,
        ColumnKind::Bool | ColumnKind::Int => ColumnType::MYSQL_TYPE_LONG,
        ColumnKind::BigInt => ColumnType::MYSQL_TYPE_LONGLONG,
        ColumnKind::Double => ColumnType::MYSQL_TYPE_DOUBLE,
        // Clients turn these into their own types: dates, exact decimals, bytes. The
        // writer takes the text and encodes it for the binary protocol where needed.
        ColumnKind::Decimal => ColumnType::MYSQL_TYPE_NEWDECIMAL,
        ColumnKind::DateTime => ColumnType::MYSQL_TYPE_DATETIME,
        ColumnKind::Date => ColumnType::MYSQL_TYPE_DATE,
        ColumnKind::Time => ColumnType::MYSQL_TYPE_TIME,
        ColumnKind::Blob => ColumnType::MYSQL_TYPE_BLOB,
        ColumnKind::Json => ColumnType::MYSQL_TYPE_JSON,
        ColumnKind::Text => ColumnType::MYSQL_TYPE_VAR_STRING,
    }
}

fn make_param_column(index: usize) -> Column {
    Column {
        table: "".to_string(),
        column: format!("p{index}"),
        encoded_name: None,
        decimals: 0,
        coltype: ColumnType::MYSQL_TYPE_VAR_STRING,
        colflags: ColumnFlags::empty(),
    }
}

fn parse_kill_connection_id(query: &str) -> Option<u32> {
    let trimmed = query.trim().trim_end_matches(';').trim();
    let upper = trimmed.to_ascii_uppercase();
    let id = upper.strip_prefix("KILL ")?.trim();
    id.parse().ok()
}

fn kill_connection(connection_id: u32) {
    if let Ok(mut killed) = KILLED_CONNECTION_IDS.lock() {
        killed.insert(connection_id);
    }
}

fn abort_if_connection_killed(connection_id: u32) -> Result<(), MySqlServerError> {
    let Ok(mut killed) = KILLED_CONNECTION_IDS.lock() else {
        return Ok(());
    };
    if killed.remove(&connection_id) {
        return Err(MySqlServerError::Io(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "MySQL server has gone away",
        )));
    }
    Ok(())
}

/// The collation for `SET NAMES`, or `None` if it is not one of the character set's.
fn collation_for(charset: Charset, collation: Option<&str>) -> Option<String> {
    let collation = collation.unwrap_or("default").to_ascii_lowercase();
    // Some clients put a character set in its place.
    if collation == "default" || Charset::named(&collation).is_some() {
        return Some(charset.default_collation().to_string());
    }
    let own = collation.starts_with(&format!("{}_", charset.name)) || (charset.name == "utf8" && collation.starts_with("utf8mb3_"));
    own.then_some(collation)
}

/// The name in `CREATE DATABASE [IF NOT EXISTS] name ...` and its relatives, given
/// the text after the keywords.
fn parse_database_name(rest: &str) -> Option<String> {
    let mut rest = rest.trim();
    for (prefix, words) in [("IF NOT EXISTS", 3), ("IF EXISTS", 2)] {
        if rest.get(..prefix.len()).is_some_and(|s| s.eq_ignore_ascii_case(prefix)) {
            rest = after_words(rest, words);
        }
    }
    let name = rest.split_whitespace().next()?.trim_matches(';').trim_matches('`').trim_matches('"');
    (!name.is_empty()).then(|| name.to_string())
}

fn parse_database_statement(sql: &str) -> bool {
    sql.split_whitespace().nth(1).is_some_and(|w| w.eq_ignore_ascii_case("DATABASE") || w.eq_ignore_ascii_case("SCHEMA"))
}

/// `SELECT ?` returns what was bound: a number for a number. PostgreSQL would settle
/// for text, knowing no better.
fn type_selected_params(sql: &str, params: &[PgParam]) -> String {
    static SELECTED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    // Only a query of its own: elsewhere the type follows from the column or the UNION.
    if !sql.starts_with("SELECT") || contains_ignore_case(sql, "UNION") {
        return sql.to_string();
    }
    let selected = SELECTED.get_or_init(|| regex::Regex::new(r#"(^SELECT )\$(\d+)( AS "|, | FROM |$)|()\$(\d+)( AS ")"#).expect("valid regex"));
    selected
        .replace_all(sql, |caps: &regex::Captures<'_>| {
            let group = |a: usize, b: usize| caps.get(a).or_else(|| caps.get(b)).map_or("", |m| m.as_str());
            let (before, index, after) = (group(1, 4), group(2, 5), group(3, 6));
            // Strings are bound as bytes; text is a number or a date.
            let cast = match index.parse::<usize>().ok().and_then(|index| params.get(index.wrapping_sub(1))) {
                Some(PgParam::Text(value)) if value.parse::<i64>().is_ok() => "::bigint",
                Some(PgParam::Text(value)) if value.parse::<u64>().is_ok() => "::numeric",
                Some(PgParam::Text(value)) if value.parse::<f64>().is_ok() => "::double precision",
                _ => "",
            };
            format!("{before}${index}{cast}{after}")
        })
        .into_owned()
}

fn decode_mysql_params(params: ParamParser<'_>, charset: Charset) -> Result<Vec<PgParam>, MiddlewareError> {
    params.into_iter().map(|param| decode_mysql_param(param, charset)).collect()
}

fn translate_preparable_sql(
    query: &str,
    cfg: &crate::config::TranslatorConfig,
) -> Result<TranslationResult, MiddlewareError> {
    match translate_sql(query, cfg) {
        Ok(result) => Ok(result),
        Err(err) if query.contains('?') => {
            let rewritten = replace_prepare_params_with_string_literals(query);
            match translate_sql(&rewritten, cfg) {
                Ok(mut result) => {
                    result.original_sql = query.to_string();
                    result.canonical_mysql_sql = restore_prepare_param_markers(&result.canonical_mysql_sql);
                    result.translated_sql = restore_prepare_param_markers(&result.translated_sql);
                    Ok(result)
                }
                Err(_) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

fn replace_prepare_params_with_string_literals(sql: &str) -> String {
    scan_prepare_placeholders(sql, |idx| format!("'{}'", prepare_param_marker(idx)))
}

fn restore_prepare_param_markers(sql: &str) -> String {
    let mut restored = sql.to_string();
    for idx in 1..=sql.matches("__mw_prepare_param_").count().max(1) {
        let quoted = format!("'{}'", prepare_param_marker(idx));
        let bare = prepare_param_marker(idx);
        restored = restored.replace(&quoted, "?");
        restored = restored.replace(&bare, "?");
    }
    restored
}

fn prepare_param_marker(index: usize) -> String {
    format!("__mw_prepare_param_{index}__")
}

fn count_prepare_placeholders(sql: &str) -> usize {
    let mut count = 0usize;
    scan_prepare_placeholders(sql, |_| {
        count += 1;
        "?".to_string()
    });
    count
}

fn rewrite_prepare_placeholders_for_postgres(sql: &str) -> Result<String, MiddlewareError> {
    // Not scan_prepare_placeholders: this is PostgreSQL's dialect already, in which a
    // backslash does not escape the quote after it.
    let (mut out, mut index, mut i) = (String::with_capacity(sql.len() + 8), 0, 0);
    while i < sql.len() {
        let end = crate::literals::skip_opaque_postgres(sql, i).unwrap_or_else(|| i + sql[i..].chars().next().map_or(1, char::len_utf8));
        if &sql[i..end] == "?" {
            index += 1;
            out.push_str(&format!("${index}"));
        } else {
            out.push_str(&sql[i..end]);
        }
        i = end;
    }
    Ok(out)
}

fn scan_prepare_placeholders(
    sql: &str,
    mut replacement: impl FnMut(usize) -> String,
) -> String {
    let mut count = 0usize;
    let mut out = String::with_capacity(sql.len() + 8);
    let mut chars = sql.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while let Some(ch) = chars.next() {
        if in_line_comment {
            out.push(ch);
            if ch == '\n' {
                in_line_comment = false;
            }
            continue;
        }

        if in_block_comment {
            out.push(ch);
            if ch == '*' && chars.peek() == Some(&'/') {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                in_block_comment = false;
            }
            continue;
        }

        if in_single {
            out.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                continue;
            }
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }

        if in_double {
            out.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                continue;
            }
            if ch == '"' {
                in_double = false;
            }
            continue;
        }

        if in_backtick {
            out.push(ch);
            if ch == '`' {
                in_backtick = false;
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                out.push(ch);
                continue;
            }
            '"' => {
                in_double = true;
                out.push(ch);
                continue;
            }
            '`' => {
                in_backtick = true;
                out.push(ch);
                continue;
            }
            '-' if chars.peek() == Some(&'-') => {
                out.push(ch);
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                in_line_comment = true;
                continue;
            }
            '#' => {
                out.push(ch);
                in_line_comment = true;
                continue;
            }
            '/' if chars.peek() == Some(&'*') => {
                out.push(ch);
                if let Some(next) = chars.next() {
                    out.push(next);
                }
                in_block_comment = true;
                continue;
            }
            '?' => {
                count += 1;
                out.push_str(&replacement(count));
                continue;
            }
            _ => {}
        }

        out.push(ch);
    }

    out
}

fn decode_mysql_param(param: opensrv_mysql::ParamValue<'_>, charset: Charset) -> Result<PgParam, MiddlewareError> {
    match param.value.into_inner() {
        ValueInner::NULL => Ok(PgParam::Null),
        ValueInner::Bytes(bytes) if !charset.is_utf8() && matches!(param.coltype, ColumnType::MYSQL_TYPE_STRING | ColumnType::MYSQL_TYPE_VAR_STRING | ColumnType::MYSQL_TYPE_VARCHAR) => {
            let text = charset.decode(bytes).ok_or_else(|| MiddlewareError::Execution(format!("invalid {} string in a parameter", charset.name)))?;
            Ok(PgParam::Bytes(text.into_bytes()))
        }
        ValueInner::Bytes(bytes) => Ok(PgParam::Bytes(bytes.to_vec())),
        ValueInner::Int(v) => Ok(PgParam::Text(v.to_string())),
        ValueInner::UInt(v) => Ok(PgParam::Text(v.to_string())),
        ValueInner::Double(v) => Ok(PgParam::Text(v.to_string())),
        ValueInner::Date(bytes) => Ok(PgParam::Text(decode_mysql_date_literal(bytes)?)),
        ValueInner::Datetime(bytes) => Ok(PgParam::Text(decode_mysql_datetime_literal(bytes)?)),
        ValueInner::Time(bytes) => Ok(PgParam::Text(decode_mysql_time_literal(bytes)?)),
    }
}

fn decode_mysql_date_literal(bytes: &[u8]) -> Result<String, MiddlewareError> {
    if bytes.len() != 4 {
        return Err(MiddlewareError::Execution(format!(
            "unsupported MySQL date parameter payload length {}",
            bytes.len()
        )));
    }
    let year = u16::from_le_bytes([bytes[0], bytes[1]]);
    let month = bytes[2];
    let day = bytes[3];
    Ok(format!("{year:04}-{month:02}-{day:02}"))
}

fn decode_mysql_datetime_literal(bytes: &[u8]) -> Result<String, MiddlewareError> {
    match bytes.len() {
        0 => Ok("0000-00-00 00:00:00".to_string()),
        4 => {
            let year = u16::from_le_bytes([bytes[0], bytes[1]]);
            let month = bytes[2];
            let day = bytes[3];
            Ok(format!("{year:04}-{month:02}-{day:02} 00:00:00"))
        }
        7 => {
            let year = u16::from_le_bytes([bytes[0], bytes[1]]);
            let month = bytes[2];
            let day = bytes[3];
            let hour = bytes[4];
            let minute = bytes[5];
            let second = bytes[6];
            Ok(format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"))
        }
        11 => {
            let year = u16::from_le_bytes([bytes[0], bytes[1]]);
            let month = bytes[2];
            let day = bytes[3];
            let hour = bytes[4];
            let minute = bytes[5];
            let second = bytes[6];
            let micros = u32::from_le_bytes([bytes[7], bytes[8], bytes[9], bytes[10]]);
            Ok(format!(
                "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{micros:06}"
            ))
        }
        len => Err(MiddlewareError::Execution(format!(
            "unsupported MySQL datetime parameter payload length {len}"
        ))),
    }
}

fn decode_mysql_time_literal(bytes: &[u8]) -> Result<String, MiddlewareError> {
    if bytes.len() != 8 && bytes.len() != 12 {
        return Err(MiddlewareError::Execution(format!(
            "unsupported MySQL time parameter payload length {}",
            bytes.len()
        )));
    }
    let is_negative = bytes[0];
    let days = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let hours = bytes[5];
    let minutes = bytes[6];
    let seconds = bytes[7];
    let micros = if bytes.len() == 12 {
        u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]])
    } else {
        0
    };

    let total_hours = days * 24 + u32::from(hours);
    let sign = if is_negative != 0 { "-" } else { "" };
    let fraction = if micros > 0 {
        format!(".{micros:06}")
    } else {
        String::new()
    };
    Ok(format!("{sign}{total_hours:02}:{minutes:02}:{seconds:02}{fraction}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TranslatorConfig;

    #[test]
    fn selected_numbers_stay_numbers() {
        let params = [PgParam::Text("1".into()), PgParam::Text("1.5".into()), PgParam::Bytes(b"2".to_vec())];
        assert_eq!(
            type_selected_params(r#"SELECT $1 AS "a", $2 AS "b", $3 AS "c" FROM t WHERE x = $1"#, &params),
            r#"SELECT $1::bigint AS "a", $2::double precision AS "b", $3 AS "c" FROM t WHERE x = $1"#
        );
        assert_eq!(type_selected_params("SELECT $1", &params), "SELECT $1::bigint");
        let union = "SELECT $1 UNION SELECT 'a'";
        assert_eq!(type_selected_params(union, &params), union);
    }

    #[test]
    fn maps_postgres_unique_violation_to_mysql_duplicate_entry() {
        let msg = "execution error: statement failed: [23505] duplicate key value violates \
                    unique constraint \"matomo_sequence_pkey\"";
        assert!(matches!(mysql_error_kind_for_message(msg), ErrorKind::ER_DUP_ENTRY));
    }

    #[test]
    fn falls_back_to_unknown_error_without_a_recognized_sqlstate() {
        let msg = "execution error: statement failed: connection reset";
        assert!(matches!(
            mysql_error_kind_for_message(msg),
            ErrorKind::ER_UNKNOWN_ERROR
        ));
    }

    #[test]
    fn translate_preparable_show_variables_like_param() {
        let result =
            translate_preparable_sql("SHOW VARIABLES LIKE ?", &TranslatorConfig::default()).unwrap();
        assert!(result.translated_sql.contains("\"Variable_name\" LIKE ?"));
    }

    #[test]
    fn translate_preparable_show_tables_like_param() {
        let result =
            translate_preparable_sql("SHOW TABLES LIKE ?", &TranslatorConfig::default()).unwrap();
        assert!(result.translated_sql.contains("table_name LIKE ?"));
    }

    #[test]
    fn count_placeholders_ignores_literals_and_comments() {
        let sql = "SELECT '?', col FROM t WHERE a = ? AND b = \"?\" /* ? */ -- ?\n AND c = ?";
        assert_eq!(count_prepare_placeholders(sql), 2);
    }

    #[test]
    fn rewrite_prepare_placeholders_for_postgres_ignores_literals_and_comments() {
        let sql = "SELECT '?', col FROM t WHERE a = ? AND note = \"?\" /* ? */ -- ?\n AND c = ?";
        let rewritten = rewrite_prepare_placeholders_for_postgres(sql).unwrap();
        assert_eq!(
            rewritten,
            "SELECT '?', col FROM t WHERE a = $1 AND note = \"?\" /* ? */ -- ?\n AND c = $2"
        );
    }

    #[test]
    fn decode_mysql_time_parameter_to_text() {
        let rendered = decode_mysql_time_literal(&[0, 1, 0, 0, 0, 2, 3, 4]).unwrap();
        assert_eq!(rendered, "26:03:04");
    }

    #[test]
    fn set_names_checks_the_collation() {
        let named = |name| Charset::named(name).unwrap();
        assert_eq!(named("utf8mb3").name, "utf8");
        assert_eq!(collation_for(named("utf8mb4"), Some("utf8")).as_deref(), Some("utf8mb4_general_ci"));
        assert_eq!(collation_for(named("utf8mb4"), Some("DEFAULT")).as_deref(), Some("utf8mb4_general_ci"));
        assert_eq!(collation_for(named("utf8"), Some("utf8_unicode_ci")).as_deref(), Some("utf8_unicode_ci"));
        assert_eq!(collation_for(named("utf8"), Some("utf8mb4_unicode_ci")), None);
    }
}

#[cfg(test)]
mod ddl_error_mapping_tests {
    use super::*;

    #[test]
    fn ddl_sqlstates_map_to_the_codes_clients_expect() {
        // Migration tools branch on these to decide "already applied".
        assert_eq!(
            mysql_error_kind_for_message("[42P16] multiple primary keys for table \"t\" are not allowed"),
            ErrorKind::ER_MULTIPLE_PRI_KEY
        );
        assert_eq!(
            mysql_error_kind_for_message("[42P07] relation \"t\" already exists"),
            ErrorKind::ER_TABLE_EXISTS_ERROR
        );
        assert_eq!(
            mysql_error_kind_for_message("[42701] column \"c\" already exists"),
            ErrorKind::ER_DUP_FIELDNAME
        );
        assert_eq!(
            mysql_error_kind_for_message("[42P01] relation \"t\" does not exist"),
            ErrorKind::ER_NO_SUCH_TABLE
        );
        assert_eq!(
            mysql_error_kind_for_message("[42703] column \"c\" does not exist"),
            ErrorKind::ER_BAD_FIELD_ERROR
        );
    }

    #[test]
    fn other_invalid_table_definitions_stay_generic() {
        // 42P16 covers more than duplicate primary keys.
        assert_eq!(
            mysql_error_kind_for_message("[42P16] cannot use column reference in DEFAULT expression"),
            ErrorKind::ER_UNKNOWN_ERROR
        );
    }
}

#[cfg(test)]
mod column_type_tests {
    use super::*;

    #[test]
    fn numeric_columns_are_announced_as_numbers() {
        // The point of announcing a type at all: a client in a language where
        // "0" is truthy must receive a number, not a string.
        assert_eq!(mysql_column_type(ColumnKind::Bool), ColumnType::MYSQL_TYPE_LONG);
        assert_eq!(mysql_column_type(ColumnKind::Int), ColumnType::MYSQL_TYPE_LONG);
        assert_eq!(mysql_column_type(ColumnKind::BigInt), ColumnType::MYSQL_TYPE_LONGLONG);
        assert_eq!(mysql_column_type(ColumnKind::Double), ColumnType::MYSQL_TYPE_DOUBLE);
    }

    #[test]
    fn other_columns_are_announced_as_what_they_are() {
        for (kind, announced) in [
            (ColumnKind::Decimal, ColumnType::MYSQL_TYPE_NEWDECIMAL),
            (ColumnKind::DateTime, ColumnType::MYSQL_TYPE_DATETIME),
            (ColumnKind::Date, ColumnType::MYSQL_TYPE_DATE),
            (ColumnKind::Time, ColumnType::MYSQL_TYPE_TIME),
            (ColumnKind::Blob, ColumnType::MYSQL_TYPE_BLOB),
            (ColumnKind::Text, ColumnType::MYSQL_TYPE_VAR_STRING),
        ] {
            assert_eq!(mysql_column_type(kind), announced);
        }
    }

    #[test]
    fn a_statement_with_its_own_variables_still_runs() {
        assert_eq!(without_statement_variables("SET STATEMENT max_statement_time=60 FOR SELECT 1"), "SELECT 1");
        assert_eq!(without_statement_variables("SET sql_mode='x FOR y'"), "SET sql_mode='x FOR y'");
    }

    #[test]
    fn ddl_commits_first() {
        for sql in ["CREATE TABLE t (a INT)", "drop table t", "ALTER TABLE t ADD b INT", "TRUNCATE t", "LOCK TABLES t WRITE"] {
            assert!(commits_implicitly(sql), "{sql}");
        }
        for sql in ["CREATE TEMPORARY TABLE t (a INT)", "INSERT INTO t VALUES (1)", "UNLOCK TABLES", "SELECT 1"] {
            assert!(!commits_implicitly(sql), "{sql}");
        }
    }

    #[test]
    fn only_separate_statements_are_split() {
        assert_eq!(split_statements("SELECT 1; SELECT ';' ;\n"), ["SELECT 1", " SELECT ';' "]);
        assert_eq!(split_statements("CREATE PROCEDURE p() BEGIN SELECT 1; END").len(), 1);
    }
}
