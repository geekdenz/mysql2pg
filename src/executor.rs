use std::{sync::{atomic::{AtomicBool, Ordering}, OnceLock}};
use async_trait::async_trait;
use serde::Serialize;
use bytes::BytesMut;
use regex::Regex;
use tokio::{net::TcpStream, sync::Mutex};
use tokio_postgres::{
    config::Host,
    types::{to_sql_checked, Format, FromSql, IsNull, ToSql, Type},
    Config as PgConfig, NoTls, SimpleQueryMessage,
};

use crate::{config::AppConfig, error::MiddlewareError, repair::{self, Failure}};


/// One column value, carried as bytes.
///
/// MySQL results are a byte stream: a `BLOB` may hold arbitrary binary (Matomo
/// stores zlib-compressed report data that way), which cannot round-trip through a
/// Rust `String`. Rendering such a column as PostgreSQL's `\x…` hex text hands the
/// client a 2x-larger ASCII string instead of its data, so values stay as bytes all
/// the way to the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldValue(pub Vec<u8>);

impl FieldValue {
    pub fn from_text(value: impl Into<String>) -> Self {
        FieldValue(value.into().into_bytes())
    }

    pub fn from_bytes(value: Vec<u8>) -> Self {
        FieldValue(value)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Lossy text view, for logging, JSON and the CLI. Binary columns are not
    /// expected to be read back through these surfaces.
    pub fn to_lossy_string(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }
}

impl Serialize for FieldValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_lossy_string())
    }
}

/// A column type as MySQL would describe it.
///
/// Kept deliberately coarse: enough for a client to parse a value into the right
/// language type, without modelling every PostgreSQL type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    /// A truth value, which MySQL has as an INT.
    Bool,
    Short,
    Int,
    BigInt,
    Double,
    Decimal,
    DateTime,
    Date,
    Time,
    Blob,
    Json,
    Text,
}

/// The table column a result column comes from.
#[derive(Debug, Clone, PartialEq)]
pub struct Origin {
    /// The table's name; its alias once the statement has been consulted.
    pub table: String,
    pub number: i16,
}

pub fn column_kind(ty: &Type) -> ColumnKind {
    match *ty {
        Type::BOOL => ColumnKind::Bool,
        Type::INT2 => ColumnKind::Short,
        Type::INT4 => ColumnKind::Int,
        Type::INT8 => ColumnKind::BigInt,
        Type::FLOAT4 | Type::FLOAT8 => ColumnKind::Double,
        Type::NUMERIC => ColumnKind::Decimal,
        Type::TIMESTAMP | Type::TIMESTAMPTZ => ColumnKind::DateTime,
        Type::DATE => ColumnKind::Date,
        Type::TIME => ColumnKind::Time,
        Type::BYTEA => ColumnKind::Blob,
        Type::JSON | Type::JSONB => ColumnKind::Json,
        _ => ColumnKind::Text,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    /// The MySQL-shaped type of each column, where it is known.
    ///
    /// Reporting every column as a string is safe for PHP, where `"0"` is falsy,
    /// but not for clients in languages where it is not: a Node client reading a
    /// boolean column gets the string `"0"`, which is truthy in JavaScript. Empty
    /// when the statement went out over the simple-query path, which carries no
    /// type information.
    #[serde(skip)]
    pub column_kinds: Vec<ColumnKind>,
    /// Digits after the decimal point, per column.
    #[serde(skip)]
    pub decimals: Vec<u8>,
    #[serde(skip)]
    pub origins: Vec<Option<Origin>>,
    /// `None` represents a real SQL `NULL`, distinct from an empty string. Losing
    /// this distinction over the MySQL wire protocol makes NULL-able columns arrive
    /// at the client as `""`, which breaks client code that (correctly) expects
    /// `NULL + int` to coerce rather than throw the way `"" + int` does.
    pub rows: Vec<Vec<Option<FieldValue>>>,
    pub row_count: u64,
    pub last_insert_id: u64,
}

#[derive(Debug, Clone)]
pub enum PgParam {
    Null,
    Text(String),
    Bytes(Vec<u8>),
}

/// The parts of `sql_mode` that change what an INSERT or UPDATE stores.
#[derive(Clone, Copy, Debug)]
pub struct InsertModes {
    pub strict: bool,
    /// Whether 0 in an AUTO_INCREMENT column asks for the next key.
    pub zero_generates_key: bool,
}

impl Default for InsertModes {
    fn default() -> Self {
        Self { strict: true, zero_generates_key: true }
    }
}

#[async_trait]
pub trait PostgresExecutor: Send + Sync {
    async fn execute_sql(&self, sql: &str) -> Result<QueryResult, MiddlewareError>;
    async fn execute_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<QueryResult, MiddlewareError>;
    async fn execute_prepared_sql(
        &self,
        sql: &str,
        params: &[PgParam],
    ) -> Result<QueryResult, MiddlewareError>;
    async fn execute_prepared_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
        params: &[PgParam],
    ) -> Result<QueryResult, MiddlewareError>;
    async fn describe_sql(&self, sql: &str) -> Result<Vec<String>, MiddlewareError>;
    async fn describe_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<Vec<String>, MiddlewareError>;
    async fn describe_prepared_sql(&self, sql: &str) -> Result<Vec<String>, MiddlewareError>;
    async fn describe_prepared_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<Vec<String>, MiddlewareError>;
    async fn create_schema(&self, schema: &str) -> Result<(), MiddlewareError>;
    /// Whether 0 in an AUTO_INCREMENT column asks for a generated key, which the
    /// session's sql_mode decides.
    fn set_insert_modes(&self, _modes: InsertModes) {}
    async fn drop_schema(&self, schema: &str) -> Result<(), MiddlewareError>;
}

pub struct TokioPostgresExecutor {
    connection_string: String,
}

impl TokioPostgresExecutor {
    pub fn new(connection_string: String) -> Self {
        Self { connection_string }
    }
}

#[async_trait]
impl PostgresExecutor for TokioPostgresExecutor {
    async fn execute_sql(&self, sql: &str) -> Result<QueryResult, MiddlewareError> {
        self.execute_sql_in_schema(None, sql).await
    }

    async fn execute_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<QueryResult, MiddlewareError> {
        let client = connect(&self.connection_string, schema).await?;
        run_statement(&client, sql, None, false, InsertModes::default()).await
    }

    async fn execute_prepared_sql(
        &self,
        sql: &str,
        params: &[PgParam],
    ) -> Result<QueryResult, MiddlewareError> {
        self.execute_prepared_sql_in_schema(None, sql, params).await
    }

    async fn execute_prepared_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
        params: &[PgParam],
    ) -> Result<QueryResult, MiddlewareError> {
        let client = connect(&self.connection_string, schema).await?;
        run_statement(&client, sql, Some(params), false, InsertModes::default()).await
    }

    async fn describe_sql(&self, sql: &str) -> Result<Vec<String>, MiddlewareError> {
        self.describe_sql_in_schema(None, sql).await
    }

    async fn describe_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<Vec<String>, MiddlewareError> {
        let client = connect(&self.connection_string, schema).await?;

        let messages = client.simple_query(sql)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("query description failed: {}", format_pg_error(&e))))?;

        for message in messages {
            match message {
                SimpleQueryMessage::RowDescription(description) => {
                    return Ok(description.iter().map(|column| column.name().to_string()).collect())
                }
                SimpleQueryMessage::Row(row) => {
                    return Ok(row.columns().iter().map(|column| column.name().to_string()).collect())
                }
                _ => {}
            }
        }

        Ok(Vec::new())
    }

    async fn describe_prepared_sql(&self, sql: &str) -> Result<Vec<String>, MiddlewareError> {
        self.describe_prepared_sql_in_schema(None, sql).await
    }

    async fn describe_prepared_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<Vec<String>, MiddlewareError> {
        let client = connect(&self.connection_string, schema).await?;
        let statement = prepare_with_compat_retry(&client, sql, false)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("statement description failed: {}", format_pg_error(&e))))?;

        Ok(statement
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect())
    }

    async fn create_schema(&self, schema: &str) -> Result<(), MiddlewareError> {
        let client = connect(&self.connection_string, None).await?;
        let sql = format!("CREATE SCHEMA IF NOT EXISTS {}", quote_ident(schema));
        client
            .batch_execute(&sql)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("schema creation failed: {}", format_pg_error(&e))))?;
        Ok(())
    }

    async fn drop_schema(&self, schema: &str) -> Result<(), MiddlewareError> {
        let client = connect(&self.connection_string, None).await?;
        let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(schema));
        client
            .batch_execute(&sql)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("schema drop failed: {}", format_pg_error(&e))))?;
        Ok(())
    }
}

pub struct SessionPostgresExecutor {
    connection_string: String,
    client: Mutex<Option<tokio_postgres::Client>>,
    /// The schema currently applied with SET search_path.
    ///
    /// Re-issuing it per statement costs a round trip, and worse: inside an
    /// aborted transaction the SET itself fails with 25P02, masking the error
    /// that aborted it and leaving the client unable to even roll back.
    applied_schema: Mutex<Option<String>>,
    /// Whether the client has an open transaction.
    ///
    /// Tracked locally rather than asked of PostgreSQL, which would cost a
    /// round trip on every statement. It decides whether a failed statement
    /// can simply be retried (outside a transaction) or has to be rolled back
    /// to a savepoint first, because a failure inside a transaction aborts it
    /// and every later statement - including the repair's catalog lookup -
    /// fails with 25P02 until it is unwound.
    in_transaction: AtomicBool,
    insert_modes: std::sync::Mutex<InsertModes>,
}

/// Does this statement open or close a transaction?
///
/// The single definition for the whole crate: the frontend reports transaction
/// status to the client and the executor decides whether to take a savepoint, and
/// the two disagreeing leaves failed statements unprotected.
pub fn transaction_state_change(sql: &str) -> Option<bool> {
    let words = sql
        .split(|c: char| c.is_whitespace() || c == ';')
        .filter(|word| !word.is_empty())
        .take(4)
        .map(|word| word.to_ascii_uppercase())
        .collect::<Vec<_>>();
    let word = |idx: usize| words.get(idx).map(String::as_str).unwrap_or_default();
    match word(0) {
        "BEGIN" => Some(true),
        "START" if word(1) == "TRANSACTION" => Some(true),
        "COMMIT" => Some(false),
        // `ROLLBACK TO [SAVEPOINT] x` and `ROLLBACK WORK TO x` unwind part of the
        // transaction and leave it open.
        "ROLLBACK" if word(1) == "TO" || word(2) == "TO" => None,
        "ROLLBACK" => Some(false),
        _ => None,
    }
}

fn is_rollback(sql: &str) -> bool {
    sql.trim_start()
        .get(..8)
        .is_some_and(|word| word.eq_ignore_ascii_case("ROLLBACK"))
}

const REPAIR_SAVEPOINT: &str = "mysql2pg_repair";

impl SessionPostgresExecutor {
    pub fn new(connection_string: String) -> Self {
        Self {
            connection_string,
            client: Mutex::new(None),
            applied_schema: Mutex::new(None),
            in_transaction: AtomicBool::new(false),
            insert_modes: std::sync::Mutex::default(),
        }
    }

    /// Record a transaction statement once PostgreSQL has accepted it.
    async fn note_transaction_statement(&self, sql: &str) {
        if let Some(open) = transaction_state_change(sql) {
            self.in_transaction.store(open, Ordering::Relaxed);
        }
        if is_rollback(sql) {
            // SET search_path is transactional, so a rollback may undo it.
            *self.applied_schema.lock().await = None;
        }
    }

    /// Runs one statement on the session's connection.
    async fn run(
        &self,
        schema: Option<&str>,
        sql: &str,
        params: Option<&[PgParam]>,
    ) -> Result<QueryResult, MiddlewareError> {
        let guard = self.acquire().await?;
        let client = guard.as_ref().unwrap();
        self.apply_schema(client, schema).await?;

        let is_transaction_control = transaction_state_change(sql).is_some() || is_rollback(sql);
        if transaction_state_change(sql) == Some(true) && self.in_transaction.load(Ordering::Relaxed) {
            // Opening a transaction commits the one already open in MySQL;
            // PostgreSQL only warns and stays in the old one.
            client
                .batch_execute("COMMIT")
                .await
                .map_err(|e| MiddlewareError::Execution(format!("statement failed: {}", format_pg_error(&e))))?;
        }

        // MySQL leaves a transaction usable after a failed statement; PostgreSQL
        // aborts it, and every later statement then fails with 25P02. Clients rely
        // on the MySQL behaviour, so statements inside a transaction run under a
        // savepoint. Transaction control itself must not: its savepoint would not
        // outlive a COMMIT, and would shadow the one being rolled back to.
        let protect = self.in_transaction.load(Ordering::Relaxed) && !is_transaction_control;
        let result = run_statement(client, sql, params, protect, self.insert_modes()).await;
        if result.is_ok() {
            self.note_transaction_statement(sql).await;
        }
        result
    }

    /// Apply the session's schema, skipping the statement when it is unchanged.
    async fn apply_schema(&self, client: &tokio_postgres::Client, schema: Option<&str>) -> Result<(), MiddlewareError> {
        let wanted = schema.map(str::trim).filter(|s| !s.is_empty());
        let mut applied = self.applied_schema.lock().await;
        if applied.as_deref() == wanted {
            return Ok(());
        }
        // A failure here must not become the caller's error. Inside an aborted
        // transaction every statement fails, including this one, and reporting
        // "failed to set schema" would replace the error that actually aborted
        // the transaction - and would stop the client's ROLLBACK getting through,
        // leaving it no way to recover.
        if let Err(err) = Self::set_schema(client, wanted).await {
            tracing::debug!("deferring schema change: {err}");
            return Ok(());
        }
        *applied = wanted.map(ToOwned::to_owned);
        Ok(())
    }

    async fn acquire(&self) -> Result<tokio::sync::MutexGuard<'_, Option<tokio_postgres::Client>>, MiddlewareError> {
        let mut guard = self.client.lock().await;
        let needs_connect = guard.as_ref().map(|c| c.is_closed()).unwrap_or(true);
        if needs_connect {
            let client = connect_with_nodelay(&self.connection_string).await?;
            *guard = Some(client);
        }
        Ok(guard)
    }

    async fn set_schema(client: &tokio_postgres::Client, schema: Option<&str>) -> Result<(), MiddlewareError> {
        if let Some(schema) = schema.filter(|s| !s.trim().is_empty()) {
            let search_path = format!("SET search_path TO {}, public", quote_ident(schema));
            client
                .batch_execute(&search_path)
                .await
                .map_err(|e| MiddlewareError::Execution(format!("failed to set schema: {}", format_pg_error(&e))))?;
        }
        Ok(())
    }
}

impl SessionPostgresExecutor {
    fn insert_modes(&self) -> InsertModes {
        *self.insert_modes.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl PostgresExecutor for SessionPostgresExecutor {
    fn set_insert_modes(&self, modes: InsertModes) {
        *self.insert_modes.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = modes;
    }

    async fn execute_sql(&self, sql: &str) -> Result<QueryResult, MiddlewareError> {
        self.execute_sql_in_schema(None, sql).await
    }

    async fn execute_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<QueryResult, MiddlewareError> {
        self.run(schema, sql, None).await
    }

    async fn execute_prepared_sql(
        &self,
        sql: &str,
        params: &[PgParam],
    ) -> Result<QueryResult, MiddlewareError> {
        self.execute_prepared_sql_in_schema(None, sql, params).await
    }

    async fn execute_prepared_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
        params: &[PgParam],
    ) -> Result<QueryResult, MiddlewareError> {
        self.run(schema, sql, Some(params)).await
    }

    async fn describe_sql(&self, sql: &str) -> Result<Vec<String>, MiddlewareError> {
        self.describe_sql_in_schema(None, sql).await
    }

    async fn describe_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<Vec<String>, MiddlewareError> {
        let guard = self.acquire().await?;
        let client = guard.as_ref().unwrap();
        self.apply_schema(client, schema).await?;

        let messages = client.simple_query(sql)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("query description failed: {}", format_pg_error(&e))))?;

        for message in messages {
            match message {
                SimpleQueryMessage::RowDescription(description) => {
                    return Ok(description.iter().map(|column| column.name().to_string()).collect())
                }
                SimpleQueryMessage::Row(row) => {
                    return Ok(row.columns().iter().map(|column| column.name().to_string()).collect())
                }
                _ => {}
            }
        }

        Ok(Vec::new())
    }

    async fn describe_prepared_sql(&self, sql: &str) -> Result<Vec<String>, MiddlewareError> {
        self.describe_prepared_sql_in_schema(None, sql).await
    }

    async fn describe_prepared_sql_in_schema(
        &self,
        schema: Option<&str>,
        sql: &str,
    ) -> Result<Vec<String>, MiddlewareError> {
        let guard = self.acquire().await?;
        let client = guard.as_ref().unwrap();
        self.apply_schema(client, schema).await?;

        // Describing can fail too, and must not abort the client's transaction.
        let statement = prepare_with_compat_retry(client, sql, self.in_transaction.load(Ordering::Relaxed))
            .await
            .map_err(|e| MiddlewareError::Execution(format!("statement description failed: {}", format_pg_error(&e))))?;

        Ok(statement
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect())
    }

    async fn create_schema(&self, schema: &str) -> Result<(), MiddlewareError> {
        let guard = self.acquire().await?;
        let client = guard.as_ref().unwrap();
        let sql = format!("CREATE SCHEMA IF NOT EXISTS {}", quote_ident(schema));
        client
            .batch_execute(&sql)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("schema creation failed: {}", format_pg_error(&e))))?;
        Ok(())
    }

    async fn drop_schema(&self, schema: &str) -> Result<(), MiddlewareError> {
        let guard = self.acquire().await?;
        let client = guard.as_ref().unwrap();
        let sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", quote_ident(schema));
        client
            .batch_execute(&sql)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("schema drop failed: {}", format_pg_error(&e))))?;
        Ok(())
    }
}

impl ToSql for PgParam {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Text(value) => {
                out.extend_from_slice(value.as_bytes());
                Ok(IsNull::No)
            }
            Self::Bytes(value) if *_ty == Type::BYTEA => {
                out.extend_from_slice(value);
                Ok(IsNull::No)
            }
            Self::Bytes(value) => {
                let value = std::str::from_utf8(value)?;
                out.extend_from_slice(value.as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, ty: &Type) -> Format {
        match self {
            Self::Bytes(_) if *ty == Type::BYTEA => Format::Binary,
            _ => Format::Text,
        }
    }

    to_sql_checked!();
}

/// Connects to PostgreSQL like [`tokio_postgres::connect`], but explicitly sets
/// `TCP_NODELAY` on the underlying socket first. The Postgres wire protocol, like
/// MySQL's, is chatty — many small sequential packets per query — so without this,
/// Nagle's algorithm interacting with the peer's delayed ACKs adds ~40ms to every
/// round trip. That is negligible for one query but compounds badly for a Matomo
/// tracking request, which issues dozens of sequential queries. Falls back to the
/// plain connect for any non-TCP host (e.g. a Unix socket), where this doesn't apply.
async fn connect_with_nodelay(
    connection_string: &str,
) -> Result<tokio_postgres::Client, MiddlewareError> {
    let config: PgConfig = connection_string
        .parse()
        .map_err(|e: tokio_postgres::Error| MiddlewareError::Execution(format!("invalid PostgreSQL connection string: {}", format_pg_error(&e))))?;

    let tcp_target = match (config.get_hosts().first(), config.get_ports().first()) {
        (Some(Host::Tcp(host)), Some(&port)) => Some((host.clone(), port)),
        _ => None,
    };

    let client = if let Some((host, port)) = tcp_target {
        let stream = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|e| MiddlewareError::Execution(format!("failed to connect to PostgreSQL: {e}")))?;
        if let Err(err) = stream.set_nodelay(true) {
            tracing::warn!("failed to set TCP_NODELAY for PostgreSQL connection: {err}");
        }
        let (client, connection) = config
            .connect_raw(stream, NoTls)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("failed to connect to PostgreSQL: {}", format_pg_error(&e))))?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                eprintln!("postgres connection error: {err}");
            }
        });
        client
    } else {
        let (client, connection) = tokio_postgres::connect(connection_string, NoTls)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("failed to connect to PostgreSQL: {}", format_pg_error(&e))))?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                eprintln!("postgres connection error: {err}");
            }
        });
        client
    };

    Ok(client)
}

async fn connect(
    connection_string: &str,
    schema: Option<&str>,
) -> Result<tokio_postgres::Client, MiddlewareError> {
    let client = connect_with_nodelay(connection_string).await?;

    if let Some(schema) = schema.filter(|schema| !schema.trim().is_empty()) {
        let search_path = format!("SET search_path TO {}, public", quote_ident(schema));
        client
            .batch_execute(&search_path)
            .await
            .map_err(|e| MiddlewareError::Execution(format!("failed to set schema: {}", format_pg_error(&e))))?;
    }

    Ok(client)
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn format_pg_error(err: &tokio_postgres::Error) -> String {
    if let Some(db_err) = err.as_db_error() {
        // The bracketed SQLSTATE is machine-parseable: the MySQL wire-protocol
        // frontend maps it back to a matching MySQL error code (see
        // `mysql_error_kind_for_message` in mysql_server.rs) so that clients relying
        // on specific error codes (e.g. Matomo's sequence table retrying on a
        // duplicate-key error) see the equivalent MySQL behavior instead of always
        // hitting a generic "unknown error".
        let mut parts = vec![format!("[{}] {}", db_err.code().code(), db_err.message())];

        if let Some(detail) = db_err.detail() {
            parts.push(format!("detail: {detail}"));
        }
        if let Some(hint) = db_err.hint() {
            parts.push(format!("hint: {hint}"));
        }
        if let Some(schema) = db_err.schema() {
            parts.push(format!("schema: {schema}"));
        }
        if let Some(table) = db_err.table() {
            parts.push(format!("table: {table}"));
        }
        if let Some(column) = db_err.column() {
            parts.push(format!("column: {column}"));
        }
        if let Some(constraint) = db_err.constraint() {
            parts.push(format!("constraint: {constraint}"));
        }

        return parts.join(" | ");
    }

    err.to_string()
}

struct IdentityTarget {
    column: String,
    /// Position among the table's columns, for an INSERT that lists none.
    ordinal: usize,
    sequence: String,
}

async fn find_identity_insert_target(
    client: &tokio_postgres::Client,
    sql: &str,
) -> Result<Option<IdentityTarget>, tokio_postgres::Error> {
    let Some(table) = insert_table_reference(sql) else {
        return Ok(None);
    };
    // to_regclass follows the search path, so temporary tables are found too.
    let row = client
        .query_opt(
            "SELECT attname::text, ordinal - 1, pg_get_serial_sequence($1, attname) FROM ( \
                 SELECT a.attname, a.attidentity, row_number() OVER (ORDER BY a.attnum) AS ordinal, \
                        pg_get_expr(ad.adbin, ad.adrelid) AS expr \
                 FROM pg_attribute a \
                 LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
                 WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped) cols \
             WHERE attidentity IN ('a', 'd') OR expr LIKE 'nextval(%' \
             ORDER BY ordinal LIMIT 1",
            &[&table],
        )
        .await?;
    Ok(row.and_then(|row| {
        Some(IdentityTarget {
            column: row.get(0),
            ordinal: row.get::<usize, i64>(1) as usize,
            sequence: row.get::<usize, Option<String>>(2)?,
        })
    }))
}

/// The table an INSERT writes to, spelled as in the statement (quotes and schema
/// included), ready for `to_regclass`.
pub fn insert_table_reference(sql: &str) -> Option<String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(r#"(?is)^\s*INSERT\s+INTO\s+((?:"(?:[^"]|"")+"|[^\W\d][\w$]*)(?:\.(?:"(?:[^"]|"")+"|[^\W\d][\w$]*))?)(?:\s|\(|$)"#)
                .expect("valid insert table regex")
        })
        .captures(sql)
        .map(|caps| caps[1].to_string())
}

/// Detects MySQL's `UPDATE ... SET col = LAST_INSERT_ID(expr) ...` idiom, used by
/// Matomo's `Sequence::getNextId()` (and other apps) to atomically increment a
/// counter and read back the new value via a later `lastInsertId()` call — without
/// relying on a real auto-increment column, so the identity-column lookup used for
/// plain `INSERT`s ([`find_identity_insert_target`]) doesn't apply. PostgreSQL has
/// no `LAST_INSERT_ID()`; this rewrites the statement to capture the value via
/// `RETURNING` instead, using the same `__mw_row_count__` / `__mw_last_insert_id__`
/// convention as [`wrap_insert_returning_sql`] so the result feeds into the MySQL
/// OK packet's `last_insert_id` field exactly like a real auto-increment would.
/// Returns `(column_name, rewritten_sql)`.
fn find_last_insert_id_update_target(sql: &str) -> Option<(String, String)> {
    let column_re = Regex::new(
        r#"(?is)^\s*UPDATE\b.*\bSET\b.*?(?:"([A-Za-z_][A-Za-z0-9_]*)"|([A-Za-z_][A-Za-z0-9_]*))\s*=\s*LAST_INSERT_ID\s*\("#,
    )
    .expect("valid LAST_INSERT_ID column regex");
    // Looked for with the values blanked out: any of them may contain the same text.
    let blanked = crate::literals::blank_strings(sql);
    let caps = column_re.captures(&blanked)?;
    let column = caps.get(1).or_else(|| caps.get(2))?.as_str().to_string();

    let unwrap_re = Regex::new(r#"(?is)LAST_INSERT_ID\s*\(\s*(.*?)\s*\)"#).expect("valid LAST_INSERT_ID unwrap regex");
    let call = unwrap_re.captures(&blanked)?;
    let (whole, inner) = (call.get(0)?, call.get(1)?);
    let stripped = format!("{}{}{}", &sql[..whole.start()], &sql[inner.range()], &sql[whole.end()..]);

    let wrapped = format!(
        "WITH updated_rows AS ({stripped} RETURNING \"{column}\") \
         SELECT COUNT(*)::BIGINT AS __mw_row_count__, COALESCE(MAX(\"{column}\"), 0)::BIGINT AS __mw_last_insert_id__ \
         FROM updated_rows"
    );
    Some((column, wrapped))
}

/// For a multi-row INSERT, LAST_INSERT_ID() is the first key generated.
fn wrap_insert_returning_sql(sql: &str, identity_column: &str) -> String {
    format!(
        "WITH inserted_rows AS ({sql} RETURNING \"{identity_column}\") \
         SELECT COUNT(*)::BIGINT AS __mw_row_count__, COALESCE(MIN(\"{identity_column}\"), 0)::BIGINT AS __mw_last_insert_id__, \
         MAX(\"{identity_column}\")::BIGINT AS __mw_highest_id__ \
         FROM inserted_rows"
    )
}

/// A column value exactly as PostgreSQL sent it, in binary format.
struct RawValue<'a>(&'a [u8]);

impl<'a> FromSql<'a> for RawValue<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(RawValue(raw))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// Renders one column of a row as MySQL wire-protocol text, preserving `None` for a
/// real SQL `NULL` rather than collapsing it into an empty string. See the `rows`
/// field doc on [`QueryResult`] for why that distinction matters to clients.
fn value_to_string(row: &tokio_postgres::Row, idx: usize, ty: &Type) -> Option<FieldValue> {
    let RawValue(raw) = row.try_get::<usize, Option<RawValue<'_>>>(idx).ok().flatten()?;
    let type_modifier = row.columns()[idx].type_modifier();
    Some(render_value(ty, type_modifier, raw))
}

/// Decodes PostgreSQL's binary representation of `ty` into MySQL's text one.
///
/// Decoded by hand rather than through a Rust type per column: those types have
/// narrower ranges than PostgreSQL's (28 digits for a decimal, no infinities for a
/// date), and a value outside the range would silently arrive as NULL.
fn render_value(ty: &Type, type_modifier: i32, raw: &[u8]) -> FieldValue {
    fn int<const N: usize>(raw: &[u8]) -> [u8; N] {
        raw.try_into().unwrap_or([0; N])
    }
    // MySQL prints as many fractional digits as the column declares.
    let fraction = |micros: i64| match type_modifier {
        1..=6 => format!(".{}", &format!("{micros:06}")[..type_modifier as usize]),
        _ => String::new(),
    };
    let clock = |micros: i64| {
        let seconds = micros / 1_000_000;
        format!("{:02}:{:02}:{:02}{}", seconds / 3600, seconds / 60 % 60, seconds % 60, fraction(micros % 1_000_000))
    };
    let day = |days: i64| {
        chrono::NaiveDate::from_ymd_opt(2000, 1, 1)
            .and_then(|epoch| epoch.checked_add_signed(chrono::Duration::days(days)))
            .map(|date| date.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "9999-12-31".to_string())
    };
    let text = match *ty {
        // MySQL has no boolean type: a truth value comes back as 1 or 0. Sending
        // PostgreSQL's "true"/"false" spelling breaks clients that cast the
        // column, because in PHP and Perl the string "false" is truthy.
        Type::BOOL => if raw.first() == Some(&1) { "1" } else { "0" }.to_string(),
        Type::INT2 => i16::from_be_bytes(int(raw)).to_string(),
        Type::INT4 => i32::from_be_bytes(int(raw)).to_string(),
        Type::INT8 => i64::from_be_bytes(int(raw)).to_string(),
        Type::OID => u32::from_be_bytes(int(raw)).to_string(),
        Type::FLOAT4 => render_float(f64::from(f32::from_be_bytes(int(raw))), f32::from_be_bytes(int(raw)).to_string()),
        Type::FLOAT8 => {
            let value = f64::from_be_bytes(int(raw));
            render_float(value, value.to_string())
        }
        Type::NUMERIC => render_numeric(raw),
        // jsonb is prefixed with a version byte.
        Type::JSONB => String::from_utf8_lossy(raw.get(1..).unwrap_or_default()).into_owned(),
        Type::TIMESTAMP | Type::TIMESTAMPTZ => match i64::from_be_bytes(int(raw)) {
            // How the zero date is held.
            i64::MIN => format!("0000-00-00 {}", clock(0)),
            i64::MAX => "9999-12-31 23:59:59".to_string(),
            micros => format!("{} {}", day(micros.div_euclid(86_400_000_000)), clock(micros.rem_euclid(86_400_000_000))),
        },
        Type::DATE => match i32::from_be_bytes(int(raw)) {
            i32::MIN => "0000-00-00".to_string(),
            days => day(i64::from(days)),
        },
        Type::TIME => clock(i64::from_be_bytes(int(raw))),
        Type::INTERVAL if raw.len() == 16 => {
            let days = i64::from(i32::from_be_bytes(int(&raw[8..12])));
            let micros = i64::from_be_bytes(int(&raw[..8])) + days * 86_400_000_000;
            format!("{}{}", if micros < 0 { "-" } else { "" }, clock(micros.abs()))
        }
        // CHAR columns: MySQL strips the padding when reading.
        Type::BPCHAR => String::from_utf8_lossy(raw).trim_end_matches(' ').to_string(),
        Type::UUID if raw.len() == 16 => {
            let hex = raw.iter().map(|b| format!("{b:02x}")).collect::<String>();
            format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
        }
        // Strings, and BYTEA, whose binary format is the bytes themselves.
        _ => return FieldValue::from_bytes(raw.to_vec()),
    };
    FieldValue::from_text(text)
}

/// MySQL switches to an exponent for very large and very small doubles.
fn render_float(value: f64, plain: String) -> String {
    let magnitude = value.abs();
    if magnitude != 0.0 && value.is_finite() && !(1e-15..1e15).contains(&magnitude) {
        format!("{value:e}")
    } else {
        plain
    }
}

/// PostgreSQL's numeric format: base-10000 digits, a weight, a sign and a scale.
fn render_numeric(raw: &[u8]) -> String {
    let word = |i: usize| raw.get(i * 2..i * 2 + 2).map(|b| i16::from_be_bytes([b[0], b[1]])).unwrap_or(0);
    let (count, weight, sign, scale) = (word(0) as usize, i32::from(word(1)), word(2) as u16, word(3) as usize);
    if sign & 0xC000 == 0xC000 {
        return "NULL".to_string(); // NaN or infinity: MySQL has neither
    }
    let digit = |i: i32| if (0..count as i32).contains(&i) { word(4 + i as usize) } else { 0 };
    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }
    if weight < 0 {
        out.push('0');
    } else {
        out.push_str(&digit(0).to_string());
        (1..=weight).for_each(|i| out.push_str(&format!("{:04}", digit(i))));
    }
    if scale > 0 {
        let fraction = (0..scale.div_ceil(4) as i32).map(|i| format!("{:04}", digit(weight + 1 + i))).collect::<String>();
        out.push('.');
        out.push_str(&fraction[..scale]);
    }
    out
}

/// MySQL builtin functions that PostgreSQL has no equivalent for. Matomo (and other
/// MySQL-native apps) call these directly in application SQL, so the middleware
/// installs matching PostgreSQL functions on startup rather than requiring a manual
/// migration step. Each entry is `(name, CREATE OR REPLACE FUNCTION ... statement)`.
const MYSQL_COMPAT_FUNCTIONS: &[(&str, &str)] = &[(
    // Everything the translator's mw_* calls rely on, installed as one unit.
    "mw_",
    concat!(include_str!("mysql_compat.sql"), "\n", include_str!("mysql_catalog.sql")),
), (
    "crc32",
    r#"
    CREATE OR REPLACE FUNCTION crc32(data bytea) RETURNS bigint AS $$
    DECLARE
        crc bigint := 4294967295;
        byte int;
        i int;
        j int;
    BEGIN
        IF data IS NULL THEN
            RETURN NULL;
        END IF;
        FOR i IN 0 .. length(data) - 1 LOOP
            byte := get_byte(data, i);
            crc := crc # byte;
            FOR j IN 1..8 LOOP
                IF (crc & 1) = 1 THEN
                    crc := (crc >> 1) # 3988292384;
                ELSE
                    crc := crc >> 1;
                END IF;
            END LOOP;
        END LOOP;
        RETURN crc # 4294967295;
    END;
    $$ LANGUAGE plpgsql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION crc32(data text) RETURNS bigint AS $$
        SELECT crc32(convert_to(data, 'UTF8'));
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "sha2",
    r#"
    -- PostgreSQL has no SHA2(); it ships native sha224/256/384/512 (PG14+) that
    -- MySQL's SHA2(str, hash_length) dispatches to by its second argument.
    CREATE OR REPLACE FUNCTION sha2(data text, hash_length integer) RETURNS text AS $$
        SELECT CASE hash_length
            WHEN 0 THEN encode(sha256(convert_to(data, 'UTF8')), 'hex')
            WHEN 256 THEN encode(sha256(convert_to(data, 'UTF8')), 'hex')
            WHEN 224 THEN encode(sha224(convert_to(data, 'UTF8')), 'hex')
            WHEN 384 THEN encode(sha384(convert_to(data, 'UTF8')), 'hex')
            WHEN 512 THEN encode(sha512(convert_to(data, 'UTF8')), 'hex')
            ELSE NULL
        END;
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "weekday",
    r#"
    -- MySQL WEEKDAY(): 0=Monday .. 6=Sunday. PostgreSQL's closest native equivalent,
    -- EXTRACT(ISODOW FROM ...), is 1=Monday..7=Sunday, so this just shifts it by one.
    CREATE OR REPLACE FUNCTION weekday(d date) RETURNS integer AS $$
        SELECT EXTRACT(ISODOW FROM d)::integer - 1;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION weekday(d timestamp) RETURNS integer AS $$
        SELECT EXTRACT(ISODOW FROM d)::integer - 1;
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "dayname",
    r#"
    CREATE OR REPLACE FUNCTION dayname(d date) RETURNS text AS $$
        SELECT trim(to_char(d, 'FMDay'));
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION dayname(d timestamp) RETURNS text AS $$
        SELECT trim(to_char(d, 'FMDay'));
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "monthname",
    r#"
    CREATE OR REPLACE FUNCTION monthname(d date) RETURNS text AS $$
        SELECT trim(to_char(d, 'FMMonth'));
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION monthname(d timestamp) RETURNS text AS $$
        SELECT trim(to_char(d, 'FMMonth'));
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "locate",
    r#"
    -- MySQL LOCATE(substr, str[, pos]) is POSITION(substr IN str) with the argument
    -- order swapped, plus an optional 1-based start position PostgreSQL has no
    -- built-in equivalent for.
    CREATE OR REPLACE FUNCTION locate(needle text, haystack text) RETURNS integer AS $$
        SELECT position(needle IN haystack);
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION locate(needle text, haystack text, start_pos integer) RETURNS integer AS $$
        SELECT CASE
            WHEN start_pos < 1 THEN 0
            ELSE (
                SELECT CASE WHEN pos = 0 THEN 0 ELSE pos + start_pos - 1 END
                FROM (SELECT position(needle IN substring(haystack FROM start_pos)) AS pos) sub
            )
        END;
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "round",
    r#"
    -- MySQL rounds floats to a given number of decimals; PostgreSQL only defines the
    -- two-argument round() for `numeric`, so ROUND(<float>, n) fails to resolve.
    -- Routing through numeric keeps MySQL's behaviour. A `real` argument reaches
    -- this via PostgreSQL's implicit widening to double precision.
    CREATE OR REPLACE FUNCTION round(value double precision, places integer) RETURNS double precision AS $$
        SELECT round(value::numeric, places)::double precision;
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "hour",
    r#"
    -- MySQL exposes date parts as functions (HOUR(t), MONTH(d), ...); PostgreSQL
    -- only has EXTRACT. Matomo's VisitTime reports call HOUR() directly.
    CREATE OR REPLACE FUNCTION hour(value time) RETURNS integer AS $$
        SELECT EXTRACT(HOUR FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION hour(value timestamp) RETURNS integer AS $$
        SELECT EXTRACT(HOUR FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION minute(value time) RETURNS integer AS $$
        SELECT EXTRACT(MINUTE FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION minute(value timestamp) RETURNS integer AS $$
        SELECT EXTRACT(MINUTE FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION second(value time) RETURNS integer AS $$
        SELECT EXTRACT(SECOND FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION second(value timestamp) RETURNS integer AS $$
        SELECT EXTRACT(SECOND FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "dayofmonth",
    r#"
    CREATE OR REPLACE FUNCTION dayofmonth(value date) RETURNS integer AS $$
        SELECT EXTRACT(DAY FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION dayofmonth(value timestamp) RETURNS integer AS $$
        SELECT EXTRACT(DAY FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    -- MySQL DAYOFWEEK() is 1=Sunday..7=Saturday; PostgreSQL's DOW is 0=Sunday..6.
    CREATE OR REPLACE FUNCTION dayofweek(value date) RETURNS integer AS $$
        SELECT EXTRACT(DOW FROM value)::integer + 1;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION dayofweek(value timestamp) RETURNS integer AS $$
        SELECT EXTRACT(DOW FROM value)::integer + 1;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION dayofyear(value date) RETURNS integer AS $$
        SELECT EXTRACT(DOY FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION dayofyear(value timestamp) RETURNS integer AS $$
        SELECT EXTRACT(DOY FROM value)::integer;
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
), (
    "hex",
    r#"
    -- MySQL HEX()/UNHEX() map onto PostgreSQL's encode()/decode(). MySQL returns
    -- uppercase hex, which matters when the result is compared as a string.
    CREATE OR REPLACE FUNCTION hex(value bytea) RETURNS text AS $$
        SELECT upper(encode(value, 'hex'));
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION hex(value text) RETURNS text AS $$
        SELECT upper(encode(convert_to(value, 'UTF8'), 'hex'));
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION hex(value bigint) RETURNS text AS $$
        SELECT upper(to_hex(value));
    $$ LANGUAGE sql IMMUTABLE STRICT;

    CREATE OR REPLACE FUNCTION unhex(value text) RETURNS bytea AS $$
        SELECT decode(value, 'hex');
    $$ LANGUAGE sql IMMUTABLE STRICT;
    "#,
)];

/// If `err` is PostgreSQL's "undefined function" error for one of our known MySQL
/// compat functions, returns that function's registered name.
fn missing_compat_function_name(err: &tokio_postgres::Error) -> Option<&'static str> {
    if err.code() != Some(&tokio_postgres::error::SqlState::UNDEFINED_FUNCTION) {
        return None;
    }
    let message = err.as_db_error()?.message().to_lowercase();
    if ["function mw_", "function public.mw_", "procedure mw_", "\"mysql2pg", "relation \"mysql2pg"].iter().any(|m| message.contains(m)) {
        return Some("mw_");
    }
    MYSQL_COMPAT_FUNCTIONS
        .iter()
        .map(|(name, _)| *name)
        .find(|name| message.contains(&format!("function {name}(")))
}

/// Creates the named compat function on `client` on demand. Used when a query fails
/// with "function does not exist" so the middleware self-heals without requiring the
/// eager startup install to have already run on this database (e.g. a fresh database,
/// or the one-shot `execute`/`translate` CLI commands, which never call
/// [`install_mysql_compat_functions`]).
async fn install_compat_function_just_in_time(client: &tokio_postgres::Client, name: &str) -> bool {
    let Some(statements) = MYSQL_COMPAT_FUNCTIONS
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, statements)| *statements)
    else {
        return false;
    };
    // A call with argument types the support file does not cover also reports an
    // undefined function; reinstalling would not help and would loop.
    if name == "mw_" {
        let present = client
            .query_one("SELECT to_regprocedure('public.mw_restore_views()') IS NOT NULL", &[])
            .await
            .map(|row| row.get::<usize, bool>(0))
            .unwrap_or(false);
        if present {
            return false;
        }
    }
    match client.batch_execute(statements).await {
        Ok(()) => {
            tracing::info!("just-in-time installed PostgreSQL compatibility function `{name}` after a query needed it");
            true
        }
        Err(err) => {
            tracing::warn!(
                "failed to just-in-time install PostgreSQL compatibility function `{name}`: {}",
                format_pg_error(&err)
            );
            false
        }
    }
}

/// Upper bound on self-healing retries for one statement. PostgreSQL reports only
/// one missing NOT NULL column per attempt, so a wide INSERT can need several passes;
/// the bound just guarantees the loop terminates.
const MAX_COMPAT_REPAIR_ATTEMPTS: usize = 24;


async fn begin_repair_savepoint(client: &tokio_postgres::Client, in_transaction: bool) -> bool {
    in_transaction
        && client
            .batch_execute(&format!("SAVEPOINT {REPAIR_SAVEPOINT}"))
            .await
            .is_ok()
}

async fn end_repair_savepoint(client: &tokio_postgres::Client, active: bool, succeeded: bool) {
    if !active {
        return;
    }
    let sql = if succeeded {
        format!("RELEASE SAVEPOINT {REPAIR_SAVEPOINT}")
    } else {
        // Rolling back keeps the savepoint defined; release it as well so a long
        // transaction does not accumulate them.
        format!("ROLLBACK TO SAVEPOINT {REPAIR_SAVEPOINT}; RELEASE SAVEPOINT {REPAIR_SAVEPOINT}")
    };
    if let Err(err) = client.batch_execute(&sql).await {
        tracing::debug!("could not close repair savepoint: {}", format_pg_error(&err));
    }
}

/// Runs one statement, repairing and retrying it where MySQL would have accepted
/// something PostgreSQL rejects.
///
/// Every statement goes through here, whichever protocol it arrived over, so a
/// repair cannot apply to one path and be missing from another. With `protect`
/// set each attempt runs under a savepoint, which is closed on *every* outcome:
/// an attempt that fails and leaves early would otherwise leave the client's
/// transaction aborted.
async fn run_statement(
    client: &tokio_postgres::Client,
    sql: &str,
    params: Option<&[PgParam]>,
    protect: bool,
    modes: InsertModes,
) -> Result<QueryResult, MiddlewareError> {
    let mut statement = match decode_bytes_for_text(client, sql).await {
        Some(decoded) => decoded,
        None => sql.to_string(),
    };
    let mut bound = params.map(<[PgParam]>::to_vec);
    let mut attempts = 0;
    loop {
        let savepoint = begin_repair_savepoint(client, protect).await;
        let outcome = attempt_statement(client, &statement, bound.as_deref(), modes).await;
        end_repair_savepoint(client, savepoint, outcome.is_ok()).await;

        let failure = match outcome {
            Ok(result) => return Ok(result),
            Err(failure) => failure,
        };
        attempts += 1;
        if let Some(attempted) = &failure.attempted {
            statement = attempted.clone();
        }
        if failure.code() == "0A000" {
            // DISTINCT, GROUP BY or an aggregate together with FOR UPDATE: lock the
            // rows first, then read them. As two statements, because the second has to
            // see what a transaction it waited for has committed.
            if let Some((lock, positions, read)) = repair::split_locking_read(&statement) {
                let bound_here = bound.as_deref().map(|all| positions.iter().filter_map(|&i| all.get(i).cloned()).collect::<Vec<_>>());
                Box::pin(run_statement(client, &lock, bound_here.as_deref(), protect, modes)).await?;
                statement = read;
                continue;
            }
        }
        if attempts <= MAX_COMPAT_REPAIR_ATTEMPTS {
            let params = bound.as_deref_mut().unwrap_or_default();
            if let Some(repaired) = repair_statement(client, &statement, params, &failure, modes).await {
                tracing::debug!("retrying as `{repaired}` after {}", format_pg_error(&failure.error));
                statement = repaired;
                continue;
            }
        }
        let mut message = format!("statement failed: {}", format_pg_error(&failure.error));
        if failure.code() == "23505" {
            // The name the client gave the index, which PostgreSQL knows by another.
            if let Some(db_error) = failure.error.as_db_error() {
                let names = client
                    .query_opt(
                        "SELECT public.mw_index_name(c.oid) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('i', 'I')",
                        &[&db_error.schema().unwrap_or_default(), &db_error.constraint().unwrap_or_default()],
                    )
                    .await;
                if let Some(name) = names.ok().flatten().and_then(|row| row.get::<_, Option<String>>(0)) {
                    message.push_str(&format!(" | index: {name}"));
                }
            }
        }
        return Err(MiddlewareError::Execution(message));
    }
}

/// The statement to retry after a failure, or `None` if it is a genuine one.
async fn repair_statement(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &mut [PgParam],
    failure: &Failure,
    modes: InsertModes,
) -> Option<String> {
    let err = &failure.error;
    // A NOT NULL column the INSERT does not mention at all.
    if let Some(repaired) = supply_mysql_implicit_default(client, sql, err).await {
        return Some(repaired);
    }
    if let Some(repaired) = repair::repair_replaced_view(sql, failure) {
        return Some(repaired);
    }
    if let Some(repaired) = repair::repair_drop(sql, failure) {
        return Some(repaired);
    }
    if let Some(name) = missing_compat_function_name(err) {
        if install_compat_function_just_in_time(client, name).await {
            return Some(sql.to_string());
        }
    }
    if let Some(repaired) = repair::repair_conflict(client, sql, failure).await {
        return Some(repaired);
    }
    // INSERT IGNORE adjusts values like a non-strict mode does.
    let lenient = (!modes.strict || find_top_level_keyword(sql, "ON CONFLICT DO NOTHING").is_some()) && failure.is_unfit_value();
    if lenient && repair::is_data_change(sql) {
        if let Some(repaired) = cast_insert_source_columns(client, sql, failure, true).await {
            return Some(repaired);
        }
        if let Some(repaired) = repair::repair_assignment_types(client, sql, failure, true).await {
            return Some(repaired);
        }
    }
    if let Some(repaired) = repair::repair_literal(sql, params, failure) {
        return Some(repaired);
    }
    if let Some(repaired) = repair::repair_parameter_type(sql, failure) {
        return Some(repaired);
    }
    if let Some(repaired) = repair::repair_identifier_case(client, sql, failure).await {
        return Some(repaired);
    }
    if let Some(repaired) = repair::repair_branch_types(sql, failure) {
        return Some(repaired);
    }
    if let Some(repaired) = cast_insert_source_columns(client, sql, failure, false).await {
        return Some(repaired);
    }
    repair::repair_assignment_types(client, sql, failure, false).await
}

fn statement_returns_rows(sql: &str) -> bool {
    let start = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    let word = start
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or_default();
    ["SELECT", "WITH", "SHOW", "VALUES", "TABLE", "EXPLAIN"]
        .iter()
        .any(|keyword| word.eq_ignore_ascii_case(keyword))
}

fn ok_result(row_count: u64, last_insert_id: u64) -> QueryResult {
    QueryResult {
        columns: Vec::new(),
        decimals: Vec::new(),
        origins: Vec::new(),
        column_kinds: Vec::new(),
        rows: Vec::new(),
        row_count,
        last_insert_id,
    }
}

/// One attempt at a statement. `params` is `None` for text-protocol statements.
async fn attempt_statement(
    client: &tokio_postgres::Client,
    sql: &str,
    params: Option<&[PgParam]>,
    modes: InsertModes,
) -> Result<QueryResult, Failure> {
    let bind_params = params
        .unwrap_or_default()
        .iter()
        .map(|param| param as &(dyn ToSql + Sync))
        .collect::<Vec<_>>();

    // A generated key has to be read back with RETURNING, for a real identity
    // column and for the `SET col = LAST_INSERT_ID(expr)` idiom alike.
    let identity = find_identity_insert_target(client, sql).await?;
    let mut generated = None;
    let mut explicit_key = false;
    if let Some(identity) = &identity {
        (generated, explicit_key) =
            repair::generate_identity_values(sql, &identity.column, identity.ordinal, &identity.sequence, modes.zero_generates_key);
    }
    let sql = generated.as_deref().unwrap_or(sql);
    let returning = match &identity {
        Some(identity) => Some(wrap_insert_returning_sql(sql, &identity.column)),
        None => find_last_insert_id_update_target(sql).map(|(_, wrapped)| wrapped),
    };
    if let Some(wrapped) = returning {
        let row = client.query_one(&wrapped, &bind_params).await.map_err(|error| Failure {
            offset: wrapped.find(sql).unwrap_or(0),
            attempted: generated.clone(),
            error,
        })?;
        let row_count = row.try_get::<usize, i64>(0).unwrap_or_default().max(0) as u64;
        let last_insert_id = row.try_get::<usize, i64>(1).unwrap_or_default().max(0) as u64;
        if let (Some(identity), true) = (&identity, explicit_key) {
            // MySQL moves AUTO_INCREMENT past an explicit key. A PostgreSQL sequence
            // stays put, and the next generated key would collide.
            let highest = row.try_get::<usize, i64>(2).unwrap_or_default();
            if highest > 0 {
                client
                    .execute(
                        "SELECT setval($1::text::regclass, $2) WHERE $2 > COALESCE(pg_sequence_last_value($1::text::regclass), 0)",
                        &[&identity.sequence, &highest],
                    )
                    .await?;
            }
        }
        return Ok(ok_result(row_count, last_insert_id));
    }

    // DDL may translate to several statements, which only the simple protocol
    // accepts. Anything returning rows needs the extended protocol instead: the
    // simple one sends everything as text, which renders a `bytea` as `\x…` hex.
    if bind_params.is_empty() && !statement_returns_rows(sql) {
        let affected = client
            .simple_query(sql)
            .await?
            .into_iter()
            .filter_map(|message| match message {
                SimpleQueryMessage::CommandComplete(rows) => Some(rows),
                _ => None,
            })
            .sum();
        return Ok(ok_result(affected, 0));
    }

    let statement = client.prepare(sql).await?;
    if statement.columns().is_empty() {
        let affected = client.execute(&statement, &bind_params).await?;
        return Ok(ok_result(affected, 0));
    }

    let rows = client.query(&statement, &bind_params).await?;
    let rendered_rows = rows
        .iter()
        .map(|row| {
            row.columns()
                .iter()
                .enumerate()
                .map(|(idx, column)| value_to_string(row, idx, column.type_()))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let origins = column_origins(client, statement.columns()).await;
    // Columns come from the statement, so names survive an empty result.
    Ok(QueryResult {
        columns: statement.columns().iter().map(|c| c.name().to_string()).collect(),
        column_kinds: statement.columns().iter().map(|c| column_kind(c.type_())).collect(),
        decimals: statement.columns().iter().map(|c| decimals(c.type_(), c.type_modifier())).collect(),
        origins,
        row_count: rendered_rows.len() as u64,
        rows: rendered_rows,
        last_insert_id: 0,
    })
}

fn decimals(ty: &Type, type_modifier: i32) -> u8 {
    match *ty {
        // "Not a fixed number of them".
        Type::FLOAT4 | Type::FLOAT8 => 31,
        Type::TIMESTAMP | Type::TIMESTAMPTZ | Type::TIME if (1..=6).contains(&type_modifier) => type_modifier as u8,
        Type::NUMERIC if type_modifier >= 4 => ((type_modifier - 4) & 0x7ff).min(38) as u8,
        _ => 0,
    }
}

/// Where the columns of a result come from. Clients that nest or qualify results by
/// table need it.
async fn column_origins(client: &tokio_postgres::Client, columns: &[tokio_postgres::Column]) -> Vec<Option<Origin>> {
    static NAMES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<u32, String>>> = std::sync::LazyLock::new(Default::default);
    let names = || NAMES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut unknown = {
        let names = names();
        columns.iter().filter_map(|c| c.table_oid()).filter(|oid| !names.contains_key(oid)).collect::<Vec<_>>()
    };
    if !unknown.is_empty() {
        unknown.sort_unstable();
        unknown.dedup();
        if let Ok(rows) = client.query("SELECT oid, relname::text FROM pg_class WHERE oid = ANY($1)", &[&unknown]).await {
            let mut names = names();
            if names.len() > 10_000 {
                names.clear();
            }
            names.extend(rows.iter().map(|row| (row.get::<_, u32>(0), row.get::<_, String>(1))));
        }
    }
    let names = names();
    columns
        .iter()
        .map(|c| Some(Origin { table: names.get(&c.table_oid()?)?.clone(), number: c.column_id()? }))
        .collect()
}

/// Split a SQL fragment on its top-level commas, ignoring those inside
/// parentheses or string literals.
fn split_top_level_commas(fragment: &str) -> Vec<(usize, usize)> {
    let bytes = fragment.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut start = 0usize;
    for (idx, byte) in bytes.iter().enumerate() {
        match byte {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'(' if !in_single && !in_double => depth += 1,
            b')' if !in_single && !in_double => depth -= 1,
            b',' if !in_single && !in_double && depth == 0 => {
                parts.push((start, idx));
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push((start, fragment.len()));
    parts
}

/// Find a keyword at nesting depth zero, outside string literals.
fn find_top_level_keyword(fragment: &str, keyword: &str) -> Option<usize> {
    let upper = fragment.to_ascii_uppercase();
    let bytes = fragment.as_bytes();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    for idx in 0..bytes.len() {
        match bytes[idx] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'(' if !in_single && !in_double => depth += 1,
            b')' if !in_single && !in_double => depth -= 1,
            _ => {}
        }
        if !in_single && !in_double && depth == 0 && upper.as_bytes()[idx..].starts_with(keyword.as_bytes()) {
            return Some(idx);
        }
    }
    None
}

/// Cast an INSERT's source columns to the types the target columns expect.
///
/// MySQL coerces freely between text and numeric types, so an application can
/// legitimately feed a string into an integer column — and a client that binds
/// every parameter as text does so on every INSERT. PostgreSQL rejects the
/// assignment with 42804.
///
/// Rather than trying to find the offending expression, the whole source is
/// wrapped in a derived table and every column cast to its target type:
///
///   INSERT INTO t (a, b) SELECT CAST(a AS int), CAST(b AS text) FROM ( <source> ) AS ...
///
/// That fixes every mismatched column in one pass and works whatever the source
/// is — a SELECT, a UNION of them, or VALUES — which matters because the column
/// positions of a UNION's branches cannot be rewritten independently.
async fn cast_insert_source_columns(
    client: &tokio_postgres::Client,
    sql: &str,
    failure: &Failure,
    lenient: bool,
) -> Option<String> {
    let db_error = failure.error.as_db_error()?;
    let mismatch = db_error.code().code() == "42804"
        && db_error.message().starts_with("column \"")
        && db_error.message().contains("but expression is of type");
    // Already wrapped: stop rather than nest wrappers forever.
    if !(mismatch || lenient) {
        return None;
    }
    rewrite_insert_source(client, sql, if lenient { Convert::Fit } else { Convert::Assign }).await
}

const SOURCE_ALIAS: &str = "mysql2pg_source";

/// How to convert the values of an INSERT to the types of its columns.
#[derive(Clone, Copy, PartialEq)]
enum Convert {
    Assign,
    Fit,
    /// Only binary strings on their way into text columns.
    DecodeBytes,
}

/// PostgreSQL does convert BYTEA to text on assignment, to `\\x41` for an `A`. MySQL
/// stores the bytes. This has to happen before the statement runs: nothing fails.
async fn decode_bytes_for_text(client: &tokio_postgres::Client, sql: &str) -> Option<String> {
    if !repair::is_data_change(sql) {
        return None;
    }
    if sql.contains("decode('") {
        let mut decoded = rewrite_insert_source(client, sql, Convert::DecodeBytes).await;
        if let Some(assigned) = repair::decode_assigned_bytes(client, decoded.as_deref().unwrap_or(sql)).await {
            decoded = Some(assigned);
        }
        if decoded.is_some() {
            return decoded;
        }
    }
    let selects = sql.get(..6).is_some_and(|word| word.eq_ignore_ascii_case("INSERT")) && find_top_level_keyword(sql, "VALUES").is_none();
    if selects { rewrite_insert_source(client, sql, Convert::DecodeBytes).await } else { None }
}

async fn rewrite_insert_source(client: &tokio_postgres::Client, sql: &str, convert: Convert) -> Option<String> {
    if sql.contains(SOURCE_ALIAS) {
        return None;
    }
    let lenient = convert == Convert::Fit;
    let table = insert_table_reference(sql)?;
    let insert_pos = find_top_level_keyword(sql, "INSERT INTO")?;
    let after_table = insert_pos + sql[insert_pos..].find(&table)? + table.len();
    let rest = &sql[after_table..];
    let all = repair::table_columns(client, &table).await?;
    let has_list = rest.trim_start().starts_with('(') && !rest.trim_start()[1..].trim_start().to_ascii_uppercase().starts_with("SELECT");
    let (columns, source_from) = if has_list {
        let open = after_table + rest.find('(')?;
        let close = matching_paren(sql, open)?;
        let columns = split_top_level_commas(&sql[open + 1..close])
            .into_iter()
            .map(|(start, end)| {
                let name = sql[open + 1..close][start..end].trim();
                let folded = if name.starts_with('"') { name.trim_matches('"').to_string() } else { name.to_lowercase() };
                all.iter().find(|c| c.name == folded)
            })
            .collect::<Option<Vec<_>>>()?;
        (columns, close + 1)
    } else {
        (all.iter().collect(), after_table)
    };

    // Clauses that must stay outside the wrapper.
    let source_region = &sql[source_from..];
    let tail_offset = ["ON CONFLICT", "RETURNING"]
        .iter()
        .filter_map(|keyword| find_top_level_keyword(source_region, keyword))
        .min();
    let (source, tail) = source_region.split_at(tail_offset.unwrap_or(source_region.len()));
    let source = source.trim();
    if source.is_empty() {
        return None;
    }

    let names = columns.iter().map(|c| quote_pg_ident(&c.name)).collect::<Vec<_>>();
    if source.get(..6).is_some_and(|word| word.eq_ignore_ascii_case("VALUES")) {
        // Each value on its own: as one derived table the rows would have to agree on
        // types, and DEFAULT would not be allowed.
        const MARKER: &str = "/* mysql2pg_cells */";
        if sql.contains(MARKER) || sql.contains("mw_fit_") {
            return None;
        }
        let mut changed = convert != Convert::DecodeBytes;
        let mut rows = Vec::new();
        for (start, end) in split_top_level_commas(&source[6..]) {
            let row = source[6..][start..end].trim();
            let cells = row.strip_prefix('(')?.strip_suffix(')')?;
            let ranges = split_top_level_commas(cells);
            if ranges.len() != columns.len() {
                return None;
            }
            let cells = ranges.into_iter().zip(&columns).map(|((start, end), column)| {
                let value = cells[start..end].trim();
                match value {
                    _ if value.eq_ignore_ascii_case("DEFAULT") => value.to_string(),
                    _ if convert == Convert::DecodeBytes => {
                        let decode = value.starts_with("decode('") && column.is_text();
                        changed |= decode;
                        if decode { format!("mw_text({value})") } else { value.to_string() }
                    }
                    _ if lenient => repair::fit(value, column),
                    _ => repair::assign(value, &column.data_type),
                }
            });
            rows.push(format!("({})", cells.collect::<Vec<_>>().join(", ")));
        }
        if !changed {
            return None;
        }
        // The marker says that the types have been seen to.
        let marker = if convert == Convert::DecodeBytes { "" } else { MARKER };
        return Some(format!("INSERT INTO {table} ({}) {marker} VALUES {} {}", names.join(", "), rows.join(", "), tail.trim()).trim_end().to_string());
    }
    if convert == Convert::DecodeBytes {
        let selected = client.prepare(source).await.ok()?;
        let decode = selected.columns().iter().zip(&columns).any(|(from, to)| *from.type_() == Type::BYTEA && to.is_text());
        if !decode {
            return None;
        }
    }
    let projection = columns
        .iter()
        .zip(&names)
        .map(|(column, name)| {
            let value = format!("{}.{name}", quote_pg_ident(SOURCE_ALIAS));
            if lenient { repair::fit(&value, column) } else { repair::assign(&value, &column.data_type) }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let names = names.join(", ");
    tracing::debug!("wrapped INSERT source in casts for {table}");
    Some(
        format!(
            "INSERT INTO {table} ({names}) SELECT {projection} FROM ( {source} ) AS {}({names}) {}",
            quote_pg_ident(SOURCE_ALIAS),
            tail.trim()
        )
        .trim_end()
        .to_string(),
    )
}

fn quote_pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}


/// Supplies MySQL's implicit default for a NOT NULL column an INSERT left out.
///
/// MySQL accepts an INSERT that omits a NOT NULL column with no DEFAULT, storing an
/// implicit default (`''` for strings, `0` for numbers). PostgreSQL rejects it with
/// 23502. This is a general dialect difference, not an application quirk — any
/// MySQL-native app can rely on it — so the column and its type are read from the
/// error and catalog rather than being special-cased by name.
///
/// The implicit default for a date is `0000-00-00`, which is held as `-infinity` and
/// rendered back as the zero date (see `render_value`).
async fn supply_mysql_implicit_default(
    client: &tokio_postgres::Client,
    sql: &str,
    err: &tokio_postgres::Error,
) -> Option<String> {
    if err.code() != Some(&tokio_postgres::error::SqlState::NOT_NULL_VIOLATION) {
        return None;
    }
    let db_err = err.as_db_error()?;
    let column = db_err.column()?;
    let table = db_err.table()?;

    let row = client
        .query_opt(
            "SELECT format_type(a.atttypid, a.atttypmod) \
             FROM pg_attribute a \
             WHERE a.attrelid = to_regclass($1) AND a.attname = $2 AND a.attnum > 0 AND NOT a.attisdropped",
            &[&table, &column],
        )
        .await
        .ok()??;
    let data_type: String = row.try_get::<usize, String>(0).ok()?;
    let default = mysql_implicit_default_literal(&data_type)?;

    let repaired = insert_column_with_value(sql, column, &default)?;
    tracing::info!(
        "supplied MySQL's implicit default for NOT NULL column {}.{} ({})",
        table,
        column,
        data_type
    );
    Some(repaired)
}

fn mysql_implicit_default_literal(data_type: &str) -> Option<&'static str> {
    let normalized = data_type.to_ascii_lowercase();
    if normalized.starts_with("character")
        || normalized.starts_with("varchar")
        || normalized.starts_with("text")
        || normalized.starts_with("citext")
    {
        return Some("''");
    }
    if normalized.starts_with("smallint")
        || normalized.starts_with("integer")
        || normalized.starts_with("bigint")
        || normalized.starts_with("numeric")
        || normalized.starts_with("decimal")
        || normalized.starts_with("real")
        || normalized.starts_with("double")
    {
        return Some("0");
    }
    if normalized.starts_with("bytea") {
        return Some("''::bytea");
    }
    // The zero date.
    if normalized.starts_with("timestamp") || normalized.starts_with("date") {
        return Some("'-infinity'");
    }
    None
}

/// Adds `column` to an INSERT's column list and `value` to each of its VALUES tuples.
/// Returns `None` for any statement shape that is not a plain
/// `INSERT INTO t (cols) VALUES (...)[, (...)]`, so unusual statements are left alone.
fn insert_column_with_value(sql: &str, column: &str, value: &str) -> Option<String> {
    let columns_open = sql.find('(')?;
    let columns_close = matching_paren(sql, columns_open)?;
    let named = |(start, end): (usize, usize)| {
        let name = sql[columns_open + 1..columns_close][start..end].trim();
        if name.starts_with('"') { name.trim_matches('"') == column } else { name.eq_ignore_ascii_case(column) }
    };
    let has_list = !sql[..columns_open].to_ascii_uppercase().contains("VALUES");
    if !has_list || split_top_level_commas(&sql[columns_open + 1..columns_close]).into_iter().any(named) {
        return None;
    }
    let values_keyword = sql[columns_close..].to_ascii_uppercase().find("VALUES")? + columns_close;

    let mut out = String::with_capacity(sql.len() + column.len() + value.len() + 8);
    out.push_str(&sql[..columns_close]);
    out.push_str(", ");
    out.push_str(&quote_ident(column));
    out.push_str(&sql[columns_close..values_keyword + "VALUES".len()]);

    // Append the value to every tuple after VALUES, leaving any trailing clause
    // (ON CONFLICT, RETURNING, ...) untouched.
    let mut cursor = values_keyword + "VALUES".len();
    let mut appended_any = false;
    while let Some(open_offset) = sql[cursor..].find('(') {
        let open = cursor + open_offset;
        // Stop at a clause that follows the tuple list rather than another tuple.
        if sql[cursor..open].chars().any(|c| c.is_alphabetic()) {
            break;
        }
        let close = matching_paren(sql, open)?;
        out.push_str(&sql[cursor..close]);
        out.push_str(", ");
        out.push_str(value);
        out.push(')');
        cursor = close + 1;
        appended_any = true;
    }
    if !appended_any {
        return None;
    }
    out.push_str(&sql[cursor..]);
    Some(out)
}

/// Index of the `)` matching the `(` at `open`, ignoring parentheses inside quotes.
fn matching_paren(sql: &str, open: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if bytes.get(open)? != &b'(' {
        return None;
    }
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    for (idx, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'(' if !in_single && !in_double => depth += 1,
            b')' if !in_single && !in_double => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

async fn prepare_with_compat_retry(
    client: &tokio_postgres::Client,
    sql: &str,
    protect: bool,
) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
    let mut statement = sql.to_string();
    for attempt in 0.. {
        let savepoint = begin_repair_savepoint(client, protect).await;
        let prepared = client.prepare(&statement).await;
        end_repair_savepoint(client, savepoint, prepared.is_ok()).await;
        let failure = match prepared {
            Ok(prepared) => return Ok(prepared),
            Err(err) => Failure::from(err),
        };
        match repair_statement(client, &statement, &mut [], &failure, InsertModes::default()).await {
            Some(repaired) if attempt < MAX_COMPAT_REPAIR_ATTEMPTS => statement = repaired,
            _ => return Err(failure.error),
        }
    }
    unreachable!("the loop only ends by returning")
}

/// Installs PostgreSQL equivalents for MySQL builtin functions that MySQL-native
/// applications rely on (e.g. Matomo's `CRC32()` action-lookup queries). Runs on
/// every startup; each statement is `CREATE OR REPLACE`, so this is idempotent and
/// safe to repeat. A failure here (e.g. insufficient privileges) is logged but does
/// not stop the middleware from serving: [`run_statement`] and
/// [`prepare_with_compat_retry`] install the same functions just-in-time on first use.
pub async fn install_mysql_compat_functions(executor: &dyn PostgresExecutor) {
    for (name, statements) in MYSQL_COMPAT_FUNCTIONS {
        // Executed as one multi-statement string (not split on `;`): a naive split
        // would cut through the dollar-quoted function bodies below and produce
        // "unterminated dollar-quoted string" errors. PostgreSQL's own parser
        // handles the `;`-separated statements and the dollar-quoting together.
        if let Err(err) = executor.execute_sql(statements).await {
            tracing::warn!(
                "could not install PostgreSQL compatibility function `{name}`: {err}; \
                 SQL relying on MySQL's `{name}()` will fail until this is created manually"
            );
        } else {
            tracing::info!("PostgreSQL compatibility function `{name}` is installed");
        }
    }
}

pub fn build_executor(cfg: &AppConfig) -> Result<std::sync::Arc<dyn PostgresExecutor>, MiddlewareError> {
    match cfg.postgres.driver.as_str() {
        "tokio-postgres" => Ok(std::sync::Arc::new(TokioPostgresExecutor::new(
            cfg.postgres.connection_string.clone(),
        ))),
        other => Err(MiddlewareError::Config(format!(
            "unsupported postgres driver `{other}`; currently supported: tokio-postgres"
        ))),
    }
}

pub fn connection_string_for_config(cfg: &AppConfig) -> Result<String, MiddlewareError> {
    match cfg.postgres.driver.as_str() {
        "tokio-postgres" => Ok(cfg.postgres.connection_string.clone()),
        other => Err(MiddlewareError::Config(format!(
            "unsupported postgres driver `{other}`; currently supported: tokio-postgres"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use tokio_postgres::types::{Format, IsNull, ToSql, Type};

    use super::{insert_table_reference, find_last_insert_id_update_target, PgParam};

    #[test]
    fn rewrites_matomo_sequence_last_insert_id_update() {
        // The exact SQL Matomo's Sequence::getNextId() issues.
        let sql = "UPDATE matomo_sequence SET value = LAST_INSERT_ID(value + 1) WHERE name = ?";
        let (column, wrapped) = find_last_insert_id_update_target(sql).expect("should detect LAST_INSERT_ID target");
        assert_eq!(column, "value");
        assert!(wrapped.contains("UPDATE matomo_sequence SET value = value + 1 WHERE name = ?"));
        assert!(wrapped.contains("RETURNING \"value\""));
        assert!(wrapped.contains("__mw_row_count__"));
        assert!(wrapped.contains("__mw_last_insert_id__"));
        assert!(!wrapped.contains("LAST_INSERT_ID"));
    }

    #[test]
    fn does_not_misdetect_ordinary_updates() {
        assert!(find_last_insert_id_update_target("UPDATE matomo_option SET option_value = ? WHERE option_name = ?").is_none());
    }

    #[test]
    fn extract_insert_table_name_supports_quoted_identifiers() {
        assert_eq!(
            insert_table_reference(r#"INSERT INTO "my site"."Page" ("name") VALUES ($1)"#).as_deref(),
            Some(r#""my site"."Page""#)
        );
    }

    #[test]
    fn extract_insert_table_name_supports_unquoted_identifiers() {
        assert_eq!(
            insert_table_reference("INSERT INTO site (name) VALUES ($1)").as_deref(),
            Some("site")
        );
    }

    #[test]
    fn renders_binary_values_as_mysql_text() {
        let text = |ty: Type, modifier: i32, raw: &[u8]| super::render_value(&ty, modifier, raw).to_lossy_string();
        let micros = 86_400_000_000i64 + 3_661_250_000;
        assert_eq!(text(Type::TIMESTAMP, -1, &micros.to_be_bytes()), "2000-01-02 01:01:01");
        assert_eq!(text(Type::TIMESTAMP, 3, &micros.to_be_bytes()), "2000-01-02 01:01:01.250");
        assert_eq!(text(Type::TIMESTAMP, 0, &i64::MIN.to_be_bytes()), "0000-00-00 00:00:00");
        assert_eq!(text(Type::DATE, -1, &(-1i32).to_be_bytes()), "1999-12-31");
        assert_eq!(text(Type::BOOL, -1, &[1]), "1");
        assert_eq!(text(Type::JSONB, -1, b"\x01{}"), "{}");
        assert_eq!(text(Type::BYTEA, -1, b"abc"), "abc");
    }

    #[test]
    fn renders_numerics_beyond_the_range_of_a_rust_decimal() {
        let numeric = |weight: i16, sign: u16, scale: i16, digits: &[i16]| {
            let mut raw = Vec::new();
            for word in [digits.len() as i16, weight, sign as i16, scale] {
                raw.extend(word.to_be_bytes());
            }
            digits.iter().for_each(|d| raw.extend(d.to_be_bytes()));
            super::render_numeric(&raw)
        };
        assert_eq!(numeric(0, 0, 2, &[12, 3400]), "12.34");
        assert_eq!(numeric(-1, 0x4000, 3, &[50]), "-0.005");
        assert_eq!(numeric(1, 0, 0, &[1]), "10000");
        assert_eq!(numeric(9, 0, 0, &[1; 10]), "1000100010001000100010001000100010001");
        assert_eq!(numeric(0, 0, 0, &[]), "0");
    }

    #[test]
    fn binary_parameter_uses_postgres_bytea_binary_format() {
        let param = PgParam::Bytes(vec![0x2d, 0xf0, 0x86, 0x00, 0xf4]);
        let mut output = BytesMut::new();

        assert!(matches!(param.encode_format(&Type::BYTEA), Format::Binary));
        assert!(matches!(
            param.to_sql(&Type::BYTEA, &mut output).unwrap(),
            IsNull::No
        ));
        assert_eq!(&output[..], &[0x2d, 0xf0, 0x86, 0x00, 0xf4]);
    }

    #[test]
    fn byte_parameter_remains_text_for_text_targets() {
        let param = PgParam::Bytes(b"Matomo".to_vec());
        let mut output = BytesMut::new();

        assert!(matches!(param.encode_format(&Type::TEXT), Format::Text));
        assert!(matches!(
            param.to_sql(&Type::TEXT, &mut output).unwrap(),
            IsNull::No
        ));
        assert_eq!(&output[..], b"Matomo");
    }
}
