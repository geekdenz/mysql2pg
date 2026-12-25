//! MySQL data definition and schema introspection.
//!
//! DDL is translated to PostgreSQL's, followed by a call that records what was
//! declared; `SHOW`, `DESCRIBE` and `information_schema` then answer from that record.
//! See `mysql_catalog.sql` for the PostgreSQL side.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value as Json};
use sqlparser::ast::{
    AlterColumnOperation, AlterTable, AlterTableOperation, ColumnDef, ColumnOption, CreateIndex, CreateTable, CreateTableLikeKind,
    CommentDef, CreateTableOptions, SqlOption, DataType, EnumMember, ExactNumberInfo, Expr, ForeignKeyConstraint, Ident, IndexColumn, IndexOption, ObjectName, RenameTableNameKind,
    Statement, TableConstraint, Value,
};

use crate::{
    error::MiddlewareError,
    repair,
    session::{skip_opaque, split_top_level},
    translator::{
        is_auto_increment, object_name_tail, postgres_string_literal, quote_ident, quote_object_name, render_index_target_expr,
        replace_backticks, sanitize_identifier_for_index_name, split_object_name, translate_data_type,
    },
};

type Translated = Result<String, MiddlewareError>;

fn unsupported(what: impl std::fmt::Display) -> MiddlewareError {
    MiddlewareError::Translation(format!("{what} is not supported for PostgreSQL translation"))
}

/// Statements this module translates completely, needing none of the text passes.
pub fn is_ddl(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(create) => create.query.is_none(),
        Statement::AlterTable(_) | Statement::CreateIndex(_) => true,
        Statement::Drop { object_type, table, .. } => matches!(object_type, sqlparser::ast::ObjectType::Index) && table.is_some(),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------

/// What to record about a table once its DDL has run.
#[derive(Default)]
struct Declarations {
    table: Map<String, Json>,
    columns: Map<String, Json>,
    indexes: Map<String, Json>,
}

impl Declarations {
    /// The `CALL` recording them, or `None` if there are none.
    fn render(&self, table: &ObjectName, keep: bool) -> Option<String> {
        let mut all = Map::new();
        for (key, value) in [("table", &self.table), ("columns", &self.columns), ("indexes", &self.indexes)] {
            if !value.is_empty() {
                all.insert(key.to_string(), Json::Object(value.clone()));
            }
        }
        (!all.is_empty()).then(|| format!("CALL mw_declare({}, {}, {keep})", table_literal(table), postgres_string_literal(&Json::Object(all).to_string())))
    }
}

fn table_literal(table: &ObjectName) -> String {
    postgres_string_literal(&quote_object_name(table))
}

// ---------------------------------------------------------------------------
// Columns
// ---------------------------------------------------------------------------

/// A column's type as MySQL's `SHOW` statements spell it.
pub fn mysql_type_name(data_type: &DataType) -> String {
    fn width(name: &str, given: &Option<u64>, default: u64, unsigned: bool) -> String {
        format!("{name}({}){}", given.unwrap_or(default), if unsigned { " unsigned" } else { "" })
    }
    fn number(name: &str, info: &ExactNumberInfo, unsigned: bool) -> String {
        let size = match info {
            ExactNumberInfo::None if name == "decimal" => "(10,0)".to_string(),
            ExactNumberInfo::None => String::new(),
            ExactNumberInfo::Precision(p) if name == "decimal" => format!("({p},0)"),
            ExactNumberInfo::Precision(_) => String::new(),
            ExactNumberInfo::PrecisionAndScale(p, s) => format!("({p},{s})"),
        };
        format!("{name}{size}{}", if unsigned { " unsigned" } else { "" })
    }
    // As MySQL prints them, backslashes doubled.
    fn members<'a>(name: &str, values: impl Iterator<Item = &'a String>) -> String {
        format!("{name}({})", values.map(|v| format!("'{}'", v.replace('\\', "\\\\").replace('\'', "''"))).collect::<Vec<_>>().join(","))
    }
    let precise = |name: &str, precision: &Option<u64>| match precision {
        Some(p) if *p > 0 => format!("{name}({p})"),
        _ => name.to_string(),
    };
    match data_type {
        DataType::Bool | DataType::Boolean => "tinyint(1)".to_string(),
        DataType::TinyInt(w) => width("tinyint", w, 4, false),
        DataType::TinyIntUnsigned(w) => width("tinyint", w, 3, true),
        DataType::SmallInt(w) | DataType::Int2(w) => width("smallint", w, 6, false),
        DataType::SmallIntUnsigned(w) | DataType::Int2Unsigned(w) => width("smallint", w, 5, true),
        DataType::MediumInt(w) => width("mediumint", w, 9, false),
        DataType::MediumIntUnsigned(w) => width("mediumint", w, 8, true),
        DataType::Int(w) | DataType::Integer(w) | DataType::Int4(w) => width("int", w, 11, false),
        DataType::IntUnsigned(w) | DataType::IntegerUnsigned(w) | DataType::Int4Unsigned(w) => width("int", w, 10, true),
        DataType::BigInt(w) | DataType::Int8(w) => width("bigint", w, 20, false),
        DataType::BigIntUnsigned(w) | DataType::Int8Unsigned(w) => width("bigint", w, 20, true),
        DataType::Decimal(i) | DataType::Dec(i) | DataType::Numeric(i) => number("decimal", i, false),
        DataType::DecimalUnsigned(i) | DataType::DecUnsigned(i) => number("decimal", i, true),
        DataType::Float(i) => number("float", i, false),
        DataType::FloatUnsigned(i) => number("float", i, true),
        DataType::Double(i) => number("double", i, false),
        DataType::DoubleUnsigned(i) => number("double", i, true),
        DataType::Real | DataType::DoublePrecision => "double".to_string(),
        DataType::RealUnsigned | DataType::DoublePrecisionUnsigned => "double unsigned".to_string(),
        DataType::Char(None) | DataType::Character(None) => "char(1)".to_string(),
        DataType::Binary(None) => "binary(1)".to_string(),
        DataType::Bit(None) => "bit(1)".to_string(),
        DataType::Datetime(p) => precise("datetime", p),
        DataType::Timestamp(p, _) => precise("timestamp", p),
        DataType::Time(p, _) => precise("time", p),
        DataType::Enum(values, _) => members(
            "enum",
            values.iter().map(|v| match v {
                EnumMember::Name(name) | EnumMember::NamedValue(name, _) => name,
            }),
        ),
        DataType::Set(values) => members("set", values.iter()),
        other => {
            let name = other.to_string().to_ascii_lowercase();
            match name.as_str() {
                "year" => "year(4)".to_string(),
                _ => name.replacen("character varying", "varchar", 1).replacen("nvarchar", "varchar", 1),
            }
        }
    }
}

struct Column {
    type_sql: String,
    not_null: bool,
    default: Option<String>,
    auto_increment: bool,
    /// Options rendered as they are: PRIMARY KEY, CHECK, a generated expression.
    other: Vec<String>,
    unique: bool,
    checks: Vec<String>,
    /// The value MySQL gives existing rows, and rows that omit the column.
    implicit_default: Option<&'static str>,
    declaration: Json,
}

fn column(name: &Ident, data_type: &DataType, options: &[&ColumnOption], warnings: &mut Vec<String>) -> Column {
    let quoted = quote_ident(&name.value);
    let mut checks = Vec::new();
    let type_sql = translate_data_type(&quoted, data_type, &mut checks, warnings);
    let mut declaration = Map::new();
    declaration.insert("type".to_string(), json!(mysql_type_name(data_type)));
    let mut column = Column {
        implicit_default: implicit_default(&type_sql),
        type_sql,
        not_null: false,
        default: None,
        auto_increment: false,
        other: Vec::new(),
        unique: false,
        checks,
        declaration: Json::Null,
    };
    for option in options {
        match option {
            ColumnOption::Null => {}
            ColumnOption::NotNull => column.not_null = true,
            ColumnOption::Default(expr) => column.default = render_default(expr, &column.type_sql),
            ColumnOption::DialectSpecific(tokens) if is_auto_increment(tokens) => {
                column.auto_increment = true;
                warnings.push(format!("rewrote AUTO_INCREMENT on column `{}` to PostgreSQL identity", name.value));
            }
            ColumnOption::OnUpdate(_) => {
                declaration.insert("on_update".to_string(), json!(true));
                warnings.push(format!("emulating ON UPDATE CURRENT_TIMESTAMP on column `{}` with a trigger", name.value));
            }
            ColumnOption::Comment(text) => {
                declaration.insert("comment".to_string(), json!(text));
            }
            ColumnOption::Collation(collation) => {
                declaration.insert("collation".to_string(), json!(collation.to_string().to_ascii_lowercase()));
                warnings.push(format!("recorded but not applied: collation of column `{}`", name.value));
            }
            ColumnOption::CharacterSet(_) => warnings.push(format!("dropped the MySQL character set option from `{}`", name.value)),
            ColumnOption::Invisible => warnings.push(format!("dropped MySQL INVISIBLE column attribute from `{}`", name.value)),
            ColumnOption::Unique(_) => column.unique = true,
            ColumnOption::Generated { generation_expr: Some(expr), .. } => {
                column.other.push(format!("GENERATED ALWAYS AS ({}) STORED", replace_backticks(&expr.to_string())));
            }
            other => column.other.push(replace_backticks(&other.to_string())),
        }
    }
    column.declaration = Json::Object(declaration);
    column
}

fn render_default(expr: &Expr, type_sql: &str) -> Option<String> {
    let literal = match expr {
        Expr::Value(value) => match &value.value {
            Value::Null => return None,
            Value::SingleQuotedString(text) | Value::DoubleQuotedString(text) => Some(text.as_str()),
            // DEFAULT b'0'
            Value::SingleQuotedByteStringLiteral(bits) => return i64::from_str_radix(bits, 2).ok().map(|n| n.to_string()),
            _ => None,
        },
        _ => None,
    };
    match literal {
        Some(text) if text.starts_with("0000-00-00") => Some("'-infinity'".to_string()),
        Some(text) if type_sql == "BYTEA" => Some(format!("convert_to({}, 'UTF8')", postgres_string_literal(text))),
        _ => Some(replace_backticks(&expr.to_string())),
    }
}

/// What MySQL stores in a NOT NULL column that was given no value.
fn implicit_default(type_sql: &str) -> Option<&'static str> {
    let name = type_sql.split(['(', ' ']).next().unwrap_or_default();
    Some(match name {
        "SMALLINT" | "INTEGER" | "BIGINT" | "NUMERIC" | "REAL" | "DOUBLE" => "0",
        "BYTEA" => "''::bytea",
        "TIMESTAMP" | "DATE" => "'-infinity'",
        "TIME" => "'00:00:00'",
        "JSONB" => return None,
        _ => "''",
    })
}

impl Column {
    fn render(&self, name: &str) -> String {
        let mut sql = format!("{} {}", quote_ident(name), self.type_sql);
        if self.not_null {
            sql.push_str(" NOT NULL");
        }
        if let Some(default) = &self.default {
            sql.push_str(&format!(" DEFAULT {default}"));
        }
        for option in &self.other {
            sql.push_str(&format!(" {option}"));
        }
        if self.auto_increment {
            sql.push_str(" GENERATED BY DEFAULT AS IDENTITY");
        }
        sql
    }
}

// ---------------------------------------------------------------------------
// Indexes
// ---------------------------------------------------------------------------

/// PostgreSQL's index names are unique per schema, MySQL's per table.
fn postgres_index_name(table: &ObjectName, name: &str) -> String {
    let prefix = sanitize_identifier_for_index_name(&object_name_tail(table));
    let name = sanitize_identifier_for_index_name(name);
    let full = if name.starts_with(&format!("{prefix}_")) { name } else { format!("{prefix}_{name}") };
    if full.len() <= 63 { full } else { shorten(&full) }
}

/// A name of 63 bytes for a longer one. Truncating could make two names equal.
pub fn shorten(name: &str) -> String {
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    let end = (0..=54).rev().find(|&i| name.is_char_boundary(i)).unwrap_or(0);
    format!("{}_{:08x}", &name[..end], hash as u32)
}

#[derive(Clone, Copy, PartialEq)]
enum IndexKind {
    Plain,
    Unique,
    FullText,
    Spatial,
}

/// The column of an index entry, and its prefix length.
fn index_column_parts(column: &IndexColumn) -> Option<(String, Option<u64>)> {
    match &column.column.expr {
        Expr::Identifier(ident) => Some((ident.value.clone(), None)),
        Expr::CompoundIdentifier(parts) => parts.last().map(|p| (p.value.clone(), None)),
        Expr::Function(function) => {
            static PREFIX: OnceLock<Regex> = OnceLock::new();
            let pattern = PREFIX.get_or_init(|| Regex::new(r#"^[`"]?(.+?)[`"]?\((\d+)\)$"#).expect("valid prefix regex"));
            pattern.captures(&function.to_string()).map(|c| (c[1].to_string(), c[2].parse().ok()))
        }
        _ => None,
    }
}

struct IndexSpec<'a> {
    name: Option<String>,
    kind: IndexKind,
    columns: &'a [IndexColumn],
    options: &'a [IndexOption],
}

/// Looks up the PostgreSQL type of a column being created in the same statement.
type ColumnTypes = Map<String, Json>;

fn create_index(
    table: &ObjectName,
    spec: IndexSpec<'_>,
    types: &ColumnTypes,
    if_not_exists: bool,
    taken: &mut Vec<String>,
    declarations: &mut Declarations,
    warnings: &mut Vec<String>,
) -> Translated {
    let parts = spec.columns.iter().map(index_column_parts).collect::<Vec<_>>();
    // An unnamed index takes the name of its first column, numbered if that is used.
    let name = spec.name.unwrap_or_else(|| {
        let first = parts.first().and_then(Option::as_ref).map(|(c, _)| c.clone()).unwrap_or_else(|| "functional_index".to_string());
        let mut name = first.clone();
        let mut number = 2;
        while taken.iter().any(|t| t.eq_ignore_ascii_case(&name)) {
            name = format!("{first}_{number}");
            number += 1;
        }
        name
    });
    taken.push(name.clone());
    let postgres_name = postgres_index_name(table, &name);

    let mut declaration = Map::new();
    declaration.insert("name".to_string(), json!(name));
    if parts.iter().flatten().any(|(_, length)| length.is_some()) || spec.kind == IndexKind::FullText {
        declaration.insert("columns".to_string(), parts.iter().flatten().map(|(c, l)| json!([c, l])).collect());
    }
    for option in spec.options {
        if let IndexOption::Comment(text) = option {
            declaration.insert("comment".to_string(), json!(text));
        }
    }

    let target = match spec.kind {
        IndexKind::FullText => {
            declaration.insert("kind".to_string(), json!("FULLTEXT"));
            warnings.push(format!("mapped FULLTEXT index `{name}` to a PostgreSQL text search index"));
            let names = parts.iter().flatten().map(|(c, _)| quote_ident(c)).collect::<Vec<_>>();
            format!("USING gin ({})", fulltext_document(&names))
        }
        IndexKind::Spatial => return Err(unsupported(format!("SPATIAL index `{name}`"))),
        _ => {
            let mut rendered = Vec::new();
            for (index_column, parts) in spec.columns.iter().zip(&parts) {
                let direction = index_column.column.options.asc.map(|asc| if asc { " ASC" } else { " DESC" }).unwrap_or_default();
                let target = match parts {
                    Some((column, None)) => quote_ident(column),
                    Some((column, Some(length))) => {
                        let sql_type = types.get(column).and_then(Json::as_str).unwrap_or_default();
                        if sql_type == "BYTEA" {
                            format!("(substring({} from 1 for {length}))", quote_ident(column))
                        } else if spec.kind == IndexKind::Plain && sql_type.starts_with("VARCHAR") {
                            // The prefix only saves space. Indexing the whole column
                            // lets ordinary comparisons use the index.
                            quote_ident(column)
                        } else {
                            format!("({})", render_index_target_expr(&index_column.column.expr)?.0)
                        }
                    }
                    None => format!("({})", replace_backticks(&index_column.column.expr.to_string())),
                };
                rendered.push(format!("{target}{direction}"));
            }
            format!("({})", rendered.join(", "))
        }
    };
    declarations.indexes.insert(postgres_name.clone(), Json::Object(declaration));
    let unique = if spec.kind == IndexKind::Unique { "UNIQUE " } else { "" };
    let if_not_exists = if if_not_exists { "IF NOT EXISTS " } else { "" };
    Ok(format!("CREATE {unique}INDEX {if_not_exists}{} ON {} {target}", quote_ident(&postgres_name), quote_object_name(table)))
}

/// The document a FULLTEXT index covers. `MATCH ... AGAINST` must build the same
/// expression for PostgreSQL to use the index.
pub fn fulltext_document(columns: &[String]) -> String {
    let text = columns.iter().map(|c| format!("COALESCE({c}::text, '')")).collect::<Vec<_>>().join(" || ' ' || ");
    format!("to_tsvector('simple'::regconfig, {text})")
}

fn ident_name(name: &Option<Ident>) -> Option<String> {
    name.as_ref().map(|n| n.value.clone())
}

/// The index a table constraint stands for, if it is one.
fn as_index(constraint: &TableConstraint) -> Option<IndexSpec<'_>> {
    Some(match constraint {
        TableConstraint::Index(index) => IndexSpec { name: ident_name(&index.name), kind: IndexKind::Plain, columns: &index.columns, options: &index.index_options },
        TableConstraint::Unique(unique) => IndexSpec {
            name: ident_name(&unique.index_name).or_else(|| ident_name(&unique.name)),
            kind: IndexKind::Unique,
            columns: &unique.columns,
            options: &unique.index_options,
        },
        TableConstraint::FulltextOrSpatial(index) => IndexSpec {
            name: ident_name(&index.opt_index_name),
            kind: if index.fulltext { IndexKind::FullText } else { IndexKind::Spatial },
            columns: &index.columns,
            options: &[],
        },
        _ => return None,
    })
}

fn foreign_key(key: &ForeignKeyConstraint) -> String {
    let list = |names: &[Ident]| names.iter().map(|n| quote_ident(&n.value)).collect::<Vec<_>>().join(", ");
    let name = key.name.as_ref().or(key.index_name.as_ref()).map(|n| format!("CONSTRAINT {} ", quote_ident(&n.value))).unwrap_or_default();
    let mut sql = format!(
        "{name}FOREIGN KEY ({}) REFERENCES {} ({})",
        list(&key.columns),
        quote_object_name(&key.foreign_table),
        list(&key.referred_columns)
    );
    if let Some(action) = &key.on_delete {
        sql.push_str(&format!(" ON DELETE {action}"));
    }
    if let Some(action) = &key.on_update {
        sql.push_str(&format!(" ON UPDATE {action}"));
    }
    sql
}

/// MySQL indexes the columns of every foreign key.
fn index_foreign_key(table: &ObjectName, key: &ForeignKeyConstraint) -> String {
    let columns = key.columns.iter().map(|c| c.value.clone()).collect::<Vec<_>>();
    let name = key.name.as_ref().map(|n| n.value.clone()).unwrap_or_else(|| columns.join("_"));
    format!(
        "CALL mw_index_foreign_key({}, {}, {}, ARRAY[{}]::text[])",
        table_literal(table),
        postgres_string_literal(&name),
        postgres_string_literal(&postgres_index_name(table, &name)),
        columns.iter().map(|c| postgres_string_literal(c)).collect::<Vec<_>>().join(", ")
    )
}

/// PRIMARY KEY, FOREIGN KEY and CHECK, as PostgreSQL table constraints.
fn table_constraint(constraint: &TableConstraint) -> Translated {
    Ok(match constraint {
        // MySQL ignores a primary key's name, and every table may use the same one.
        TableConstraint::PrimaryKey(key) => {
            let columns = key.columns.iter().filter_map(index_column_parts).map(|(c, _)| quote_ident(&c)).collect::<Vec<_>>();
            format!("PRIMARY KEY ({})", columns.join(", "))
        }
        TableConstraint::ForeignKey(key) => foreign_key(key),
        TableConstraint::Check(check) => {
            let name = check.name.as_ref().map(|n| format!("CONSTRAINT {} ", quote_ident(&n.value))).unwrap_or_default();
            format!("{name}CHECK ({})", replace_backticks(&check.expr.to_string()))
        }
        other => return Err(unsupported(format!("constraint `{other}`"))),
    })
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

pub fn create_table(create: &CreateTable, warnings: &mut Vec<String>) -> Translated {
    let temporary = if create.temporary { "TEMPORARY " } else { "" };
    let if_not_exists = if create.if_not_exists { "IF NOT EXISTS " } else { "" };
    let mut statements = Vec::new();
    if create.or_replace {
        statements.push(format!("DROP TABLE IF EXISTS {}", quote_object_name(&create.name)));
    }
    let head = format!("CREATE {temporary}TABLE {if_not_exists}{}", quote_object_name(&create.name));
    if let Some(CreateTableLikeKind::Plain(like) | CreateTableLikeKind::Parenthesized(like)) = &create.like {
        statements.push(format!("{head} (LIKE {} INCLUDING ALL)", quote_object_name(&like.name)));
        return Ok(statements.join("; "));
    }
    if create.inherits.is_some() || create.clone.is_some() || create.external {
        return Err(unsupported("this CREATE TABLE variant"));
    }

    let mut declarations = Declarations::default();
    let mut types = ColumnTypes::new();
    let mut items = Vec::new();
    let mut checks = Vec::new();
    let mut indexes = Vec::new();
    let mut taken = Vec::new();
    for definition in &create.columns {
        let options = definition.options.iter().map(|o| &o.option).collect::<Vec<_>>();
        let column = column(&definition.name, &definition.data_type, &options, warnings);
        items.push(column.render(&definition.name.value));
        checks.extend(column.checks.iter().cloned());
        types.insert(definition.name.value.clone(), json!(column.type_sql));
        declarations.columns.insert(definition.name.value.clone(), column.declaration.clone());
        if column.unique {
            indexes.push(create_unique_column_index(&create.name, &definition.name, create.if_not_exists, &mut taken, &mut declarations));
        }
    }
    for constraint in &create.constraints {
        match as_index(constraint) {
            Some(spec) => {
                warnings.push(format!("rewrote MySQL inline KEY/INDEX `{}` to a separate PostgreSQL CREATE INDEX statement", spec.name.as_deref().unwrap_or("<unnamed>")));
                indexes.push(create_index(&create.name, spec, &types, create.if_not_exists, &mut taken, &mut declarations, warnings)?);
            }
            None => {
                items.push(table_constraint(constraint)?);
                if let TableConstraint::ForeignKey(key) = constraint {
                    indexes.push(index_foreign_key(&create.name, key));
                }
            }
        }
    }
    items.extend(checks);

    let options = create.table_options.to_string();
    let option = |pattern: &str| Regex::new(pattern).ok()?.captures(&options).map(|c| c[1].to_string());
    if let Some(collation) = option(r"(?i)\bCOLLATE\s*=?\s*'?(\w+)") {
        declarations.table.insert("collation".to_string(), json!(collation.to_ascii_lowercase()));
    }
    if let CreateTableOptions::Plain(options) | CreateTableOptions::With(options) | CreateTableOptions::Options(options) = &create.table_options {
        for option in options {
            if let SqlOption::Comment(CommentDef::WithEq(comment) | CommentDef::WithoutEq(comment)) = option {
                declarations.table.insert("comment".to_string(), json!(comment));
            }
        }
    }
    if !options.trim().is_empty() {
        warnings.push("stripped MySQL-specific CREATE TABLE options".to_string());
    }

    match &create.query {
        Some(query) if items.is_empty() => statements.push(format!("{head} AS {query}")),
        // The SELECT adds the columns that were not declared, and fills the table.
        // Dollar quoted, so that the text passes still see the query.
        Some(query) => {
            statements.push(format!("{head} ({})", items.join(", ")));
            indexes.push(format!("CALL mw_create_select({}, $mw${query}$mw$)", table_literal(&create.name)));
        }
        None => statements.push(format!("{head} ({})", items.join(", "))),
    }
    statements.extend(indexes);
    statements.extend(declarations.render(&create.name, create.if_not_exists));
    if !create.temporary {
        statements.push("CALL mw_restore_views()".to_string());
    }
    if let Some(start) = option(r"(?i)\bAUTO_INCREMENT\s*=?\s*(\d+)") {
        statements.push(format!("CALL mw_set_auto_increment({}, {start})", table_literal(&create.name)));
    }
    Ok(statements.join("; "))
}

fn create_unique_column_index(table: &ObjectName, column: &Ident, if_not_exists: bool, taken: &mut Vec<String>, declarations: &mut Declarations) -> String {
    let postgres_name = postgres_index_name(table, &column.value);
    taken.push(column.value.clone());
    declarations.indexes.insert(postgres_name.clone(), json!({ "name": column.value }));
    format!(
        "CREATE UNIQUE INDEX {}{} ON {} ({})",
        if if_not_exists { "IF NOT EXISTS " } else { "" },
        quote_ident(&postgres_name),
        quote_object_name(table),
        quote_ident(&column.value)
    )
}

pub fn create_index_statement(create: &CreateIndex, warnings: &mut Vec<String>) -> Translated {
    let mut declarations = Declarations::default();
    let spec = IndexSpec {
        name: create.name.as_ref().map(|n| object_name_tail(n).trim_matches('`').trim_matches('"').to_string()),
        kind: if create.unique { IndexKind::Unique } else { IndexKind::Plain },
        columns: &create.columns,
        options: &create.index_options,
    };
    let sql = create_index(&create.table_name, spec, &ColumnTypes::new(), create.if_not_exists, &mut Vec::new(), &mut declarations, warnings)?;
    Ok([Some(sql), declarations.render(&create.table_name, false)].into_iter().flatten().collect::<Vec<_>>().join("; "))
}

pub fn drop_index(table: &ObjectName, name: &str) -> String {
    format!("CALL mw_drop_index({}, {})", table_literal(table), postgres_string_literal(name))
}

/// `ALTER TABLE`, one PostgreSQL statement per operation where order matters. MySQL
/// clients rely on it, as in `DROP PRIMARY KEY, ADD PRIMARY KEY (...)`.
pub fn alter_table(alter: &AlterTable, warnings: &mut Vec<String>) -> Translated {
    let table = &alter.name;
    let mut declarations = Declarations::default();
    let mut statements: Vec<String> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut after: Vec<String> = Vec::new();
    let mut types = ColumnTypes::new();
    let mut taken = Vec::new();
    let mut renamed: Option<String> = None;
    let head = format!("ALTER TABLE {}{}", if alter.if_exists { "IF EXISTS " } else { "" }, quote_object_name(table));
    let flush = |pending: &mut Vec<String>, statements: &mut Vec<String>| {
        if !pending.is_empty() {
            statements.push(format!("{head} {}", pending.join(", ")));
            pending.clear();
        }
    };

    for operation in &alter.operations {
        match operation {
            AlterTableOperation::AddConstraint { constraint, .. } => match as_index(constraint) {
                Some(spec) => {
                    flush(&mut pending, &mut statements);
                    statements.push(create_index(table, spec, &types, false, &mut taken, &mut declarations, warnings)?);
                }
                None => {
                    pending.push(format!("ADD {}", table_constraint(constraint)?));
                    if let TableConstraint::ForeignKey(key) = constraint {
                        flush(&mut pending, &mut statements);
                        statements.push(index_foreign_key(table, key));
                    }
                }
            },
            AlterTableOperation::AddColumn { if_not_exists, column_def, column_position, .. } => {
                add_column(column_def, *if_not_exists, &mut pending, &mut after, &mut types, &mut declarations, warnings);
                if column_position.is_some() {
                    warnings.push(format!("dropped the position clause from ALTER TABLE ADD COLUMN `{}`", column_def.name.value));
                }
                if column_def.options.iter().any(|o| matches!(o.option, ColumnOption::Unique(_))) {
                    flush(&mut pending, &mut statements);
                    statements.push(create_unique_column_index(table, &column_def.name, false, &mut taken, &mut declarations));
                }
            }
            AlterTableOperation::ModifyColumn { col_name, data_type, options, .. } => {
                flush(&mut pending, &mut statements);
                statements.extend(modify_column(table, col_name, data_type, options, &mut types, &mut declarations, warnings));
            }
            AlterTableOperation::ChangeColumn { old_name, new_name, data_type, options, .. } => {
                flush(&mut pending, &mut statements);
                if old_name.value != new_name.value {
                    statements.push(rename_column(table, old_name, new_name));
                }
                statements.extend(modify_column(table, new_name, data_type, options, &mut types, &mut declarations, warnings));
            }
            AlterTableOperation::RenameColumn { old_column_name, new_column_name } => {
                flush(&mut pending, &mut statements);
                statements.push(rename_column(table, old_column_name, new_column_name));
            }
            AlterTableOperation::DropColumn { column_names, if_exists, .. } => {
                for name in column_names {
                    // MySQL drops the column's checks and its part of any index with it.
                    pending.push(format!("DROP COLUMN {}{} CASCADE", if *if_exists { "IF EXISTS " } else { "" }, quote_ident(&name.value)));
                }
            }
            AlterTableOperation::AlterColumn { column_name, op } => {
                let action = match op {
                    AlterColumnOperation::SetDefault { value } => format!("SET DEFAULT {}", render_default(value, "").unwrap_or_else(|| "NULL".to_string())),
                    other => other.to_string(),
                };
                pending.push(format!("ALTER COLUMN {} {action}", quote_ident(&column_name.value)));
            }
            AlterTableOperation::DropForeignKey { name, .. } => pending.push(format!("DROP CONSTRAINT {}", quote_ident(&name.value))),
            AlterTableOperation::DropConstraint { if_exists, name, .. } => {
                pending.push(format!("DROP CONSTRAINT {}{}", if *if_exists { "IF EXISTS " } else { "" }, quote_ident(&name.value)))
            }
            AlterTableOperation::DropPrimaryKey { .. } => {
                flush(&mut pending, &mut statements);
                statements.push(drop_index(table, "PRIMARY"));
            }
            AlterTableOperation::DropIndex { name } => {
                flush(&mut pending, &mut statements);
                statements.push(drop_index(table, &name.value));
            }
            AlterTableOperation::RenameTable { table_name: RenameTableNameKind::To(name) | RenameTableNameKind::As(name) } => {
                renamed = Some(object_name_tail(name).trim_matches('`').trim_matches('"').to_string());
            }
            AlterTableOperation::AutoIncrement { value, .. } => {
                statements.push(format!("CALL mw_set_auto_increment({}, {})", table_literal(table), value.value));
            }
            AlterTableOperation::Algorithm { .. } | AlterTableOperation::Lock { .. } => {}
            other => return Err(unsupported(format!("ALTER TABLE operation `{other}`"))),
        }
    }
    flush(&mut pending, &mut statements);
    flush(&mut after, &mut statements);
    statements.extend(declarations.render(table, false));
    if let Some(name) = renamed {
        statements.push(format!("CALL mw_rename_table({}, {})", table_literal(table), postgres_string_literal(&name)));
    }
    if statements.is_empty() {
        statements.push(no_op(table));
    }
    Ok(statements.join("; "))
}

/// Fails if the table does not exist, and otherwise does nothing.
fn no_op(table: &ObjectName) -> String {
    format!("CALL mw_declare({}, '{{}}', true)", table_literal(table))
}

fn rename_column(table: &ObjectName, old: &Ident, new: &Ident) -> String {
    format!("CALL mw_rename_column({}, {}, {})", table_literal(table), postgres_string_literal(&old.value), postgres_string_literal(&new.value))
}

fn add_column(
    definition: &ColumnDef,
    if_not_exists: bool,
    pending: &mut Vec<String>,
    after: &mut Vec<String>,
    types: &mut ColumnTypes,
    declarations: &mut Declarations,
    warnings: &mut Vec<String>,
) {
    let options = definition.options.iter().map(|o| &o.option).collect::<Vec<_>>();
    let mut column = column(&definition.name, &definition.data_type, &options, warnings);
    let name = quote_ident(&definition.name.value);
    // Existing rows get the type's implicit default. The column does not keep it.
    let backfill = column.not_null && column.default.is_none() && !column.auto_increment && column.other.is_empty();
    let implicit = column.implicit_default.filter(|_| backfill);
    if let Some(default) = implicit {
        column.default = Some(default.to_string());
        warnings.push(format!("filled existing rows of NOT NULL column `{}` with MySQL's implicit default {default}", definition.name.value));
    }
    pending.push(format!("ADD COLUMN {}{}", if if_not_exists { "IF NOT EXISTS " } else { "" }, column.render(&definition.name.value)));
    if implicit.is_some() {
        // Not in the same ALTER: PostgreSQL performs all drops first.
        after.push(format!("ALTER COLUMN {name} DROP DEFAULT"));
    }
    pending.extend(column.checks.iter().map(|check| format!("ADD {check}")));
    types.insert(definition.name.value.clone(), json!(column.type_sql));
    declarations.columns.insert(definition.name.value.clone(), column.declaration);
}

fn modify_column(
    table: &ObjectName,
    name: &Ident,
    data_type: &DataType,
    options: &[ColumnOption],
    types: &mut ColumnTypes,
    declarations: &mut Declarations,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let column = column(name, data_type, &options.iter().collect::<Vec<_>>(), warnings);
    let text = |value: Option<&str>| value.map(postgres_string_literal).unwrap_or_else(|| "NULL".to_string());
    let checks = column.checks.iter().map(|c| postgres_string_literal(c)).collect::<Vec<_>>().join(", ");
    let mut statements = vec![format!(
        "CALL mw_modify_column({}, {}, {}, {}, {}, {}, {}, {}, ARRAY[{checks}]::text[])",
        table_literal(table),
        postgres_string_literal(&name.value),
        postgres_string_literal(&column.type_sql),
        postgres_string_literal(&repair::cast_to(&quote_ident(&name.value), &column.type_sql.to_ascii_lowercase())),
        column.not_null,
        text(column.default.as_deref()),
        column.auto_increment,
        text(column.implicit_default),
    )];
    if !column.other.is_empty() {
        let options = column.other.iter().map(|o| format!("ADD {o}").replace("ADD PRIMARY KEY", &format!("ADD PRIMARY KEY ({})", quote_ident(&name.value)))).collect::<Vec<_>>();
        statements.push(format!("ALTER TABLE {} {}", quote_object_name(table), options.join(", ")));
    }
    types.insert(name.value.clone(), json!(column.type_sql));
    declarations.columns.insert(name.value.clone(), column.declaration);
    statements
}

/// Takes the parts out of an `ALTER TABLE` that the parser does not know: table
/// options, which mean nothing to PostgreSQL, and `RENAME INDEX`.
///
/// Returns the statement without them (or `None` if nothing is left), and what to run
/// in addition.
pub fn split_alter_table(sql: &str) -> Option<(Option<String>, Vec<String>)> {
    static HEAD: OnceLock<Regex> = OnceLock::new();
    static OPTION: OnceLock<Regex> = OnceLock::new();
    static RENAME: OnceLock<Regex> = OnceLock::new();
    static COMMENT: OnceLock<Regex> = OnceLock::new();
    let head = HEAD.get_or_init(|| Regex::new(r"(?is)^\s*ALTER\s+(?:ONLINE\s+|IGNORE\s+)*TABLE\s+(?:IF\s+EXISTS\s+)?((?:`[^`]+`|[\w$]+)(?:\s*\.\s*(?:`[^`]+`|[\w$]+))?)\s+").expect("valid ALTER regex"));
    let option = OPTION.get_or_init(|| {
        Regex::new(r"(?is)^(?:ENGINE|TYPE|(?:DEFAULT\s+)?(?:CHARSET|CHARACTER\s+SET|COLLATE)|CONVERT\s+TO|ROW_FORMAT|KEY_BLOCK_SIZE|COMMENT|CHECKSUM|DELAY_KEY_WRITE|PACK_KEYS|MAX_ROWS|MIN_ROWS|AVG_ROW_LENGTH|STATS_\w+|PAGE_CHECKSUM|TRANSACTIONAL|(?:DISABLE|ENABLE)\s+KEYS|ORDER\s+BY|FORCE|ALGORITHM|LOCK|INSERT_METHOD|UNION|TABLESPACE)\b")
            .expect("valid table option regex")
    });
    let rename = RENAME.get_or_init(|| Regex::new(r"(?is)^RENAME\s+(?:INDEX|KEY)\s+[`]?([^`\s]+)[`]?\s+TO\s+[`]?([^`\s]+)[`]?$").expect("valid RENAME INDEX regex"));
    let comment = COMMENT.get_or_init(|| Regex::new(r"(?is)\bCOMMENT\s*=?\s*'((?:[^']|'')*)'").expect("valid COMMENT regex"));

    let caps = head.captures(sql)?;
    let operations = split_top_level(sql[caps[0].len()..].trim_end().trim_end_matches(';'));
    let table = ObjectName::from(caps[1].split('.').map(|part| Ident::new(part.trim().trim_matches('`'))).collect::<Vec<_>>());
    let mut kept = Vec::new();
    let mut extra = Vec::new();
    // ORDER BY's columns are separated by commas like everything else.
    let mut ordering = false;
    for operation in &operations {
        ordering = ordering && operation.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '`' | ' ' | '.'));
        if ordering {
            continue;
        }
        if let Some(names) = rename.captures(operation) {
            extra.push(format!(
                "CALL mw_rename_index({}, {}, {}, {})",
                table_literal(&table),
                postgres_string_literal(&names[1]),
                postgres_string_literal(&names[2]),
                postgres_string_literal(&postgres_index_name(&table, &names[2]))
            ));
        } else if option.is_match(operation) {
            ordering = operation.to_ascii_uppercase().starts_with("ORDER");
            if let Some(text) = comment.captures(operation) {
                let mut declarations = Declarations::default();
                declarations.table.insert("comment".to_string(), json!(text[1].replace("''", "'")));
                extra.extend(declarations.render(&table, false));
            }
        } else {
            kept.push(*operation);
        }
    }
    if kept.len() == operations.len() {
        return None;
    }
    if kept.is_empty() {
        if extra.is_empty() {
            extra.push(no_op(&table));
        }
        return Some((None, extra));
    }
    Some((Some(format!("{}{}", &caps[0], kept.join(", "))), extra))
}

/// `UPDATE ... ORDER BY ... LIMIT`, split before the ORDER BY the parser rejects.
pub fn split_update_order(sql: &str) -> Option<(&str, &str)> {
    if !sql.trim_start().get(..6).is_some_and(|s| s.eq_ignore_ascii_case("UPDATE")) {
        return None;
    }
    let (mut depth, mut i) = (0i32, 0);
    while i < sql.len() {
        if let Some(end) = skip_opaque(sql, i) {
            i = end;
            continue;
        }
        match sql.as_bytes()[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'o' | b'O' if depth == 0 && i > 0 && sql.as_bytes()[i - 1].is_ascii_whitespace() => {
                let mut words = sql[i..].split_whitespace();
                if words.next().is_some_and(|w| w.eq_ignore_ascii_case("ORDER")) && words.next().is_some_and(|w| w.eq_ignore_ascii_case("BY")) {
                    return Some((&sql[..i], &sql[i..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// SHOW and DESCRIBE
// ---------------------------------------------------------------------------

/// The table as arguments to `mw_table`, which fails if it does not exist.
fn table_oid(table: &ObjectName) -> Result<String, MiddlewareError> {
    let (schema, name) = split_object_name(table)?;
    Ok(format!("mw_table({}, {})", schema.as_deref().map(postgres_string_literal).unwrap_or_else(|| "NULL".to_string()), postgres_string_literal(&name)))
}

/// The rest of a catalog query's FROM: restricts a view `x` to one table.
///
/// Scalar subqueries rather than a join, because PostgreSQL pushes only the former
/// into the view; with a join it works out every column of every table first.
fn only_table(view: &str, table: &ObjectName) -> Result<String, MiddlewareError> {
    let oid = table_oid(table)?;
    Ok(format!(
        "mysql2pg.{view} x WHERE x.table_schema = (SELECT n.nspname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = {oid}) \
         AND x.table_name = (SELECT c.relname::text FROM pg_class c WHERE c.oid = {oid})"
    ))
}

/// `filter` is a condition on the quoted output columns.
pub fn show_columns(table: &ObjectName, full: bool, filter: Option<&str>) -> Translated {
    let (collation, details) = if full {
        ("x.collation_name AS \"Collation\", ", ", x.privileges AS \"Privileges\", x.column_comment AS \"Comment\"")
    } else {
        ("", "")
    };
    Ok(format!(
        "SELECT * FROM (SELECT x.column_name AS \"Field\", x.column_type AS \"Type\", {collation}x.is_nullable AS \"Null\", x.column_key AS \"Key\", \
         x.column_default AS \"Default\", x.extra AS \"Extra\"{details} FROM {} ORDER BY x.ordinal_position) AS show_columns{}",
        only_table("columns", table)?,
        filter.map(|f| format!(" WHERE {f}")).unwrap_or_default()
    ))
}

pub fn show_index(table: &ObjectName, filter: Option<&str>) -> Translated {
    Ok(format!(
        "SELECT * FROM (SELECT x.table_name AS \"Table\", x.non_unique AS \"Non_unique\", x.index_name AS \"Key_name\", x.seq_in_index AS \"Seq_in_index\", \
         x.column_name AS \"Column_name\", x.collation AS \"Collation\", x.cardinality AS \"Cardinality\", x.sub_part AS \"Sub_part\", x.packed AS \"Packed\", \
         x.nullable AS \"Null\", x.index_type AS \"Index_type\", x.comment AS \"Comment\", x.index_comment AS \"Index_comment\", x.is_visible AS \"Visible\", \
         x.expression AS \"Expression\" FROM {}) AS show_index_rows{} ORDER BY \"Key_name\" <> 'PRIMARY', \"Non_unique\", \"Key_name\", \"Seq_in_index\"",
        only_table("statistics", table)?,
        filter.map(|f| format!(" WHERE {f}")).unwrap_or_default()
    ))
}

pub fn show_create_table(table: &ObjectName) -> Translated {
    let (_, name) = split_object_name(table)?;
    Ok(format!("SELECT {} AS \"Table\", mw_show_create_table({}) AS \"Create Table\"", postgres_string_literal(&name), table_oid(table)?))
}

/// Quotes the named output columns of a SHOW statement where a filter refers to them.
/// MySQL matches them in any capitalisation.
pub fn quote_show_columns(filter: &str, columns: &[&str]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < filter.len() {
        let byte = filter.as_bytes()[i];
        if byte == b'\'' {
            let end = skip_opaque(filter, i).unwrap_or(filter.len());
            out.push_str(&filter[i..end]);
            i = end;
        } else if byte == b'"' {
            // Without ANSI_QUOTES this is a string.
            let end = skip_opaque(filter, i).unwrap_or(filter.len());
            out.push_str(&postgres_string_literal(&filter[i + 1..end - 1]));
            i = end;
        } else if byte == b'`' || byte.is_ascii_alphabetic() || byte == b'_' {
            let end = if byte == b'`' { skip_opaque(filter, i).unwrap_or(filter.len()) } else { i + filter[i..].find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(filter.len() - i) };
            let word = filter[i..end].trim_matches('`');
            match columns.iter().find(|c| c.eq_ignore_ascii_case(word)) {
                Some(column) => out.push_str(&quote_ident(column)),
                None => out.push_str(&filter[i..end]),
            }
            i = end;
        } else {
            let ch = filter[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_names_stay_within_postgres_limits_and_distinct() {
        let table = ObjectName::from(vec![Ident::new("Pages")]);
        assert_eq!(postgres_index_name(&table, "slug"), "pages_slug");
        assert_eq!(postgres_index_name(&table, "pages_slug"), "pages_slug");
        let long = "x".repeat(70);
        let (a, b) = (postgres_index_name(&table, &format!("{long}a")), postgres_index_name(&table, &format!("{long}b")));
        assert!(a.len() <= 63 && b.len() <= 63 && a != b);
    }

    #[test]
    fn table_options_are_taken_out_of_alter_table() {
        let (rest, extra) = split_alter_table("ALTER TABLE `t` ADD x INT, ENGINE=InnoDB, RENAME INDEX a TO b").unwrap();
        assert_eq!(rest.as_deref(), Some("ALTER TABLE `t` ADD x INT"));
        assert!(extra[0].starts_with("CALL mw_rename_index("));
        assert!(split_alter_table("ALTER TABLE t ORDER BY a, b").unwrap().0.is_none());
        assert!(split_alter_table("ALTER TABLE t ADD x INT DEFAULT 1").is_none());
    }

    #[test]
    fn finds_the_order_by_of_an_update_only() {
        assert_eq!(split_update_order("UPDATE t SET a = 1 ORDER BY b LIMIT 1").unwrap().1, "ORDER BY b LIMIT 1");
        assert!(split_update_order("UPDATE t SET a = (SELECT b FROM u ORDER BY b LIMIT 1)").is_none());
        assert!(split_update_order("UPDATE t SET a = ' ORDER BY '").is_none());
    }

    #[test]
    fn show_filters_match_their_columns_in_any_case() {
        assert_eq!(quote_show_columns("key_name = \"a\" AND `Non_unique` = 0", &["Key_name", "Non_unique"]), "\"Key_name\" = 'a' AND \"Non_unique\" = 0");
    }
}
