//! MySQL expression semantics, applied to the parsed statement.
//!
//! PostgreSQL accepts a good deal of MySQL syntax and gives it a different meaning:
//! `7/2` is 3, `NOW()` is the start of the transaction, `LENGTH()` counts characters.
//! It also has a real boolean type where MySQL only has numbers, so `WHERE active`,
//! `flag = 1` and `SUM(a = b)` all fail. Working on the AST rather than on text lets
//! each expression be judged by where it appears: a comparison is a truth value in a
//! `WHERE` and the number 1 or 0 in a `SELECT` list.
//!
//! Anything that needs more than a rewrite calls an `mw_*` function defined in
//! `mysql_compat.sql`.

use std::ops::ControlFlow;

use sqlparser::ast::{
    helpers::attached_token::AttachedToken, AlterTableOperation, Assignment, AssignmentTarget, BinaryOperator, CaseWhen,
    CastKind, ColumnOption, DataType, Delete, ExactNumberInfo, Expr, FromTable, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList, FunctionArguments,
    DuplicateTreatment, GroupByExpr, Ident, Insert, JoinConstraint, JoinOperator, LimitClause,
    ObjectName, Offset, OffsetRows, OnInsert, OrderByExpr, OrderByKind, Query, Select, SelectItem,
    SetExpr, Statement, TableConstraint, TableFactor, TableObject, TableWithJoins, UnaryOperator, Update, Value,
    ValueWithSpan, Visit, VisitMut, Visitor, VisitorMut,
};
use sqlparser::tokenizer::Span;

use crate::{error::MiddlewareError, parser::parse_postgres_sql};

/// Column name standing for "every column of the target table". The executor, which
/// can see the catalog, expands it.
pub const ALL_COLUMNS_MARKER: &str = "__mw_all_columns__";

/// Applies MySQL semantics to `statement` in place. `pipes_as_concat` follows the
/// session's sql_mode: by default MySQL's `||` is a logical OR. `functions` is the
/// `rewrite_mysql_functions` setting.
pub fn apply(statement: &mut Statement, pipes_as_concat: bool, functions: bool) {
    number_placeholders(statement);
    ignore_case_in_like(statement);
    let mut pass = Semantics { pipes_as_concat, functions };
    let _: ControlFlow<()> = VisitMut::visit(statement, &mut pass);
    pass_long_lists_as_arrays(statement);
}

/// A PostgreSQL function takes 100 arguments at most, and `ORDER BY FIELD(id, …)` may
/// well name more.
fn pass_long_lists_as_arrays(statement: &mut Statement) {
    let _: ControlFlow<()> = sqlparser::ast::visit_expressions_mut(statement, |expr| {
        if let Expr::Function(Function { name, args: FunctionArguments::List(list), .. }) = expr {
            let variadic = ["mw_field", "mw_elt", "mw_concat_ws"].iter().find(|known| name.to_string() == **known);
            if let Some(known) = variadic.filter(|_| list.args.len() > 100) {
                let rest = list.args.split_off(1).iter().map(ToString::to_string).collect::<Vec<_>>();
                *name = ObjectName::from(vec![Ident::new(format!("{known}_list"))]);
                list.args.push(FunctionArg::Unnamed(FunctionArgExpr::Expr(raw(format!("ARRAY[{}]", rest.join(", "))))));
            }
        }
        ControlFlow::Continue(())
    });
}

/// LIKE ignores case, unless one side is a binary string.
///
/// The same is true of `=`, but there a PostgreSQL index would no longer apply, so
/// that one is left as a documented difference.
fn ignore_case_in_like(statement: &mut Statement) {
    let is_binary = |expr: &Expr| matches!(expr, Expr::Cast { data_type: DataType::Binary(_), .. });
    let _: ControlFlow<()> = sqlparser::ast::visit_expressions_mut(statement, |expr| {
        if let Expr::Like { negated, any, expr: subject, pattern, escape_char } = expr {
            if !is_binary(subject) && !is_binary(pattern) {
                *expr = Expr::ILike { negated: *negated, any: *any, expr: Box::new(take(subject)), pattern: Box::new(take(pattern)), escape_char: escape_char.take() };
            }
        }
        ControlFlow::Continue(())
    });
}

struct Semantics {
    pipes_as_concat: bool,
    functions: bool,
}

/// Numbers `?` placeholders in source order.
///
/// Several rewrites move or repeat parts of a statement (`LIMIT ?, ?` swaps its two
/// operands), after which counting `?` left to right would bind the wrong values.
fn number_placeholders(statement: &mut Statement) {
    struct Collect(Vec<Span>);
    impl Visitor for Collect {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let Expr::Value(ValueWithSpan { value: Value::Placeholder(p), span }) = expr {
                if p == "?" {
                    self.0.push(*span);
                }
            }
            ControlFlow::Continue(())
        }
    }
    struct Assign(Vec<Span>);
    impl VisitorMut for Assign {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if let Expr::Value(ValueWithSpan { value: Value::Placeholder(p), span }) = expr {
                if p == "?" {
                    if let Ok(index) = self.0.binary_search_by_key(&(span.start.line, span.start.column), |s| (s.start.line, s.start.column)) {
                        *p = format!("${}", index + 1);
                    }
                }
            }
            ControlFlow::Continue(())
        }
    }
    // The search text of MATCH ... AGAINST is a bare value without a position, so with
    // one of those the order of appearance in the tree has to do.
    struct InOrder {
        next: usize,
        fulltext: bool,
        assign: bool,
    }
    impl VisitorMut for InOrder {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            let placeholder = match expr {
                Expr::MatchAgainst { match_value: Value::Placeholder(p), .. } => {
                    self.fulltext = true;
                    p
                }
                Expr::Value(ValueWithSpan { value: Value::Placeholder(p), .. }) => p,
                _ => return ControlFlow::Continue(()),
            };
            if self.assign && placeholder == "?" {
                self.next += 1;
                *placeholder = format!("${}", self.next);
            }
            ControlFlow::Continue(())
        }
    }
    let mut in_order = InOrder { next: 0, fulltext: false, assign: false };
    let _: ControlFlow<()> = VisitMut::visit(statement, &mut in_order);
    if in_order.fulltext {
        in_order.assign = true;
        let _: ControlFlow<()> = VisitMut::visit(statement, &mut in_order);
        return;
    }

    let mut spans = Collect(Vec::new());
    let _: ControlFlow<()> = Visit::visit(statement, &mut spans);
    let mut spans = spans.0;
    spans.sort_by_key(|s| (s.start.line, s.start.column));
    let _: ControlFlow<()> = VisitMut::visit(statement, &mut Assign(spans));
}

// ---------------------------------------------------------------------------
// Expression helpers
// ---------------------------------------------------------------------------

fn value(value: Value) -> Expr {
    Expr::Value(ValueWithSpan { value, span: Span::empty() })
}

pub fn number(n: impl ToString) -> Expr {
    value(Value::Number(n.to_string(), false))
}

fn string(s: &str) -> Expr {
    value(Value::SingleQuotedString(s.to_string()))
}

/// SQL text emitted verbatim. Only for fragments no later pass needs to inspect.
fn raw(sql: impl Into<String>) -> Expr {
    Expr::Identifier(Ident { value: sql.into(), quote_style: None, span: Span::empty() })
}

pub fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function(Function {
        name: ObjectName::from(vec![Ident::new(name)]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: args.into_iter().map(|a| FunctionArg::Unnamed(FunctionArgExpr::Expr(a))).collect(),
            clauses: vec![],
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
    })
}

fn cast(expr: Expr, data_type: DataType) -> Expr {
    Expr::Cast { kind: CastKind::Cast, expr: Box::new(expr), data_type, array: false, format: None }
}

fn nested(expr: Expr) -> Expr {
    Expr::Nested(Box::new(expr))
}

fn binary(left: Expr, op: BinaryOperator, right: Expr) -> Expr {
    Expr::BinaryOp { left: Box::new(left), op, right: Box::new(right) }
}

fn take(expr: &mut Expr) -> Expr {
    std::mem::replace(expr, value(Value::Null))
}

fn is_string_literal(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(v) if matches!(v.value, Value::SingleQuotedString(_) | Value::DoubleQuotedString(_)))
}

fn literal_text(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => Some(s),
            _ => None,
        },
        _ => None,
    }
}

fn is_number_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Value(v) => matches!(v.value, Value::Number(_, _)),
        Expr::UnaryOp { op: UnaryOperator::Minus | UnaryOperator::Plus, expr } => is_number_literal(expr),
        _ => false,
    }
}

fn is_placeholder(expr: &Expr) -> bool {
    matches!(expr, Expr::Value(v) if matches!(v.value, Value::Placeholder(_)))
}

fn mw_text(expr: Expr) -> Expr {
    if is_string_literal(&expr) {
        expr
    } else if is_placeholder(&expr) {
        cast(expr, DataType::Text)
    } else {
        call("mw_text", vec![expr])
    }
}

fn mw_str(expr: Expr) -> Expr {
    if is_string_literal(&expr) {
        cast(expr, DataType::Text)
    } else if is_placeholder(&expr) {
        cast(expr, DataType::Text)
    } else {
        call("mw_str", vec![expr])
    }
}

fn mw_int(expr: Expr) -> Expr {
    if is_number_literal(&expr) && !expr.to_string().contains(['.', 'e', 'E']) {
        // Lengths and positions beyond the range all mean the same.
        match expr.to_string().parse::<i128>() {
            Ok(n) if i32::try_from(n).is_err() => number(if n < 0 { i32::MIN + 1 } else { i32::MAX }),
            _ => expr,
        }
    } else {
        cast(call("mw_bigint", vec![expr]), DataType::Integer(None))
    }
}

/// Whether PostgreSQL gives this expression type boolean, in its MySQL spelling or
/// its translated one.
pub fn yields_boolean(expr: &Expr, pipes_as_concat: bool) -> bool {
    match expr {
        Expr::BinaryOp { op, .. } => match op {
            BinaryOperator::StringConcat => !pipes_as_concat,
            BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
            | BinaryOperator::And
            | BinaryOperator::Or
            | BinaryOperator::Xor
            | BinaryOperator::Spaceship
            | BinaryOperator::Regexp
            | BinaryOperator::PGRegexMatch
            | BinaryOperator::PGRegexIMatch
            | BinaryOperator::PGRegexNotMatch
            | BinaryOperator::PGRegexNotIMatch => true,
            _ => false,
        },
        Expr::UnaryOp { op: UnaryOperator::Not | UnaryOperator::BangNot, .. } => true,
        Expr::Nested(inner) => yields_boolean(inner, pipes_as_concat),
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::Exists { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::RLike { .. }
        | Expr::Between { .. }
        | Expr::IsDistinctFrom(_, _)
        | Expr::IsNotDistinctFrom(_, _)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_)
        | Expr::AnyOp { .. }
        | Expr::AllOp { .. }
        | Expr::MatchAgainst { .. } => true,
        _ => false,
    }
}

impl Semantics {
    fn is_bool(&self, expr: &Expr) -> bool {
        yields_boolean(expr, self.pipes_as_concat)
    }

    /// Makes `expr` usable where PostgreSQL requires a boolean.
    fn to_bool(&self, expr: &mut Expr) {
        match expr {
            Expr::Nested(inner) => self.to_bool(inner),
            Expr::Value(v) => match &v.value {
                Value::Boolean(_) => {}
                Value::Null => *expr = cast(take(expr), DataType::Boolean),
                Value::Number(n, _) => {
                    let truth = n.to_string().parse::<f64>().map(|n| n != 0.0).unwrap_or(true);
                    *expr = value(Value::Boolean(truth));
                }
                _ => *expr = call("mw_truth", vec![take(expr)]),
            },
            _ if self.is_bool(expr) => {}
            Expr::Function(f) if is_named(f, "mw_truth") => {}
            _ => *expr = call("mw_truth", vec![take(expr)]),
        }
    }

    /// Makes `expr` a value: MySQL's truth values are the numbers 1 and 0.
    fn to_value(&self, expr: &mut Expr) {
        match expr {
            Expr::Nested(inner) => self.to_value(inner),
            Expr::Value(ValueWithSpan { value: Value::Boolean(b), .. }) => *expr = number(i32::from(*b)),
            // As a value, a full text match is its relevance.
            Expr::MatchAgainst { .. } => *expr = fulltext_match(expr, true),
            _ if self.is_bool(expr) => *expr = cast(take(expr), DataType::Int(None)),
            _ => {}
        }
    }

    fn select(&self, select: &mut Select) {
        select.optimizer_hint = None;
        select.select_modifiers = None;
        for item in &mut select.projection {
            if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item {
                self.to_value(expr);
            }
        }
        for from in &mut select.from {
            self.table(from);
        }
        // `FROM DUAL` is no table at all.
        if let [TableWithJoins { relation: TableFactor::Table { name, .. }, joins }] = select.from.as_slice() {
            if joins.is_empty() && name.to_string().eq_ignore_ascii_case("dual") {
                select.from.clear();
            }
        }
        if let Some(selection) = &mut select.selection {
            self.to_bool(selection);
        }
        if let GroupByExpr::Expressions(exprs, _) = &mut select.group_by {
            exprs.iter_mut().for_each(|e| self.to_value(e));
        }
        resolve_having_aliases(select);
        if let Some(having) = &mut select.having {
            self.to_bool(having);
        }
    }

    fn column_option(&self, option: &mut ColumnOption) {
        match option {
            ColumnOption::Default(expr) => self.to_value(expr),
            ColumnOption::Check(check) => self.to_bool(&mut check.expr),
            _ => {}
        }
    }

    fn body(&self, body: &mut SetExpr) {
        match body {
            SetExpr::Select(select) => self.select(select),
            SetExpr::SetOperation { left, right, .. } => {
                self.body(left);
                self.body(right);
            }
            _ => {}
        }
    }

    fn table_factor(&self, factor: &mut TableFactor) {
        match factor {
            TableFactor::NestedJoin { table_with_joins, .. } => self.table(table_with_joins),
            other => strip_table_hints(other),
        }
    }

    fn table(&self, table: &mut TableWithJoins) {
        self.table_factor(&mut table.relation);
        for join in &mut table.joins {
            self.table_factor(&mut join.relation);
            let operator = std::mem::replace(&mut join.join_operator, JoinOperator::CrossApply);
            join.join_operator = match operator {
                // MySQL's JOIN, INNER JOIN and CROSS JOIN are one operator and the
                // condition is optional on all of them.
                JoinOperator::Join(c) | JoinOperator::Inner(c) | JoinOperator::CrossJoin(c) | JoinOperator::StraightJoin(c) => match c {
                    JoinConstraint::None => JoinOperator::CrossJoin(JoinConstraint::None),
                    c => JoinOperator::Join(c),
                },
                other => other,
            };
            if let JoinOperator::Join(c)
            | JoinOperator::Left(c)
            | JoinOperator::LeftOuter(c)
            | JoinOperator::Right(c)
            | JoinOperator::RightOuter(c) = &mut join.join_operator
            {
                if let JoinConstraint::On(expr) = c {
                    self.to_bool(expr);
                }
            }
        }
    }
}

fn strip_table_hints(factor: &mut TableFactor) {
    match factor {
        TableFactor::Table { index_hints, partitions, name, .. } => {
            index_hints.clear();
            partitions.clear();
            quote_mixed_case_relation(name);
        }
        _ => {}
    }
}

/// Table names are case-sensitive in MySQL on Linux and DDL creates them exactly as
/// written, so an unquoted reference must not be folded to lower case either.
fn quote_mixed_case_relation(name: &mut ObjectName) {
    let text = name.to_string().to_ascii_lowercase();
    if text.starts_with("information_schema") || text.starts_with("performance_schema") || text.starts_with("mysql.") || text == "dual" {
        return;
    }
    for part in &mut name.0 {
        if let sqlparser::ast::ObjectNamePart::Identifier(ident) = part {
            if ident.quote_style.is_none() && ident.value.chars().any(|c| c.is_ascii_uppercase()) {
                ident.quote_style = Some('`');
            }
        }
    }
}

/// MySQL lets HAVING name a SELECT alias, and lets it filter an ungrouped query.
fn resolve_having_aliases(select: &mut Select) {
    let Some(having) = &mut select.having else { return };
    let aliases = select
        .projection
        .iter()
        .filter_map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias } => Some((alias.value.clone(), expr.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    substitute_aliases(having, &aliases);

    let grouped = match &select.group_by {
        GroupByExpr::Expressions(exprs, modifiers) => !exprs.is_empty() || !modifiers.is_empty(),
        GroupByExpr::All(_) => true,
    };
    let aggregates = contains_aggregate(having)
        || select.projection.iter().any(|item| match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => contains_aggregate(e),
            _ => false,
        });
    if !grouped && !aggregates {
        let having = nested(select.having.take().expect("checked above"));
        select.selection = Some(match select.selection.take() {
            Some(selection) => binary(nested(selection), BinaryOperator::And, having),
            None => having,
        });
    }
}

fn substitute_aliases(expr: &mut Expr, aliases: &[(String, Expr)]) {
    struct Substitute<'a> {
        aliases: &'a [(String, Expr)],
        aggregate_depth: usize,
    }
    impl VisitorMut for Substitute<'_> {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if is_aggregate_call(expr) {
                self.aggregate_depth += 1;
            }
            ControlFlow::Continue(())
        }
        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            if is_aggregate_call(expr) {
                self.aggregate_depth = self.aggregate_depth.saturating_sub(1);
            }
            // Inside an aggregate the name means the table's column.
            if self.aggregate_depth == 0 {
                if let Expr::Identifier(ident) = expr {
                    if let Some((_, target)) = self.aliases.iter().find(|(name, _)| name.eq_ignore_ascii_case(&ident.value)) {
                        let same = matches!(target, Expr::Identifier(t) if t.value.eq_ignore_ascii_case(&ident.value));
                        if !same {
                            *expr = nested(target.clone());
                        }
                    }
                }
            }
            ControlFlow::Continue(())
        }
    }
    let _: ControlFlow<()> = VisitMut::visit(expr, &mut Substitute { aliases, aggregate_depth: 0 });
}

const AGGREGATES: &[&str] = &[
    "COUNT", "SUM", "AVG", "MIN", "MAX", "GROUP_CONCAT", "STRING_AGG", "STD", "STDDEV", "STDDEV_POP",
    "STDDEV_SAMP", "VARIANCE", "VAR_POP", "VAR_SAMP", "BIT_AND", "BIT_OR", "BIT_XOR", "JSON_ARRAYAGG",
    "JSON_OBJECTAGG", "JSONB_AGG", "JSONB_OBJECT_AGG", "ANY_VALUE",
];

fn is_aggregate_call(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(f) if f.over.is_none() && AGGREGATES.iter().any(|name| is_named(f, name)))
}

pub fn contains_aggregate(expr: &Expr) -> bool {
    /// The aggregates of a subquery are its own.
    struct Find {
        subqueries: usize,
    }
    impl Visitor for Find {
        type Break = ();
        fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.subqueries += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
            self.subqueries -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(_) if self.subqueries == 0 && is_aggregate_call(expr) => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }
    }
    sqlparser::ast::Visit::visit(expr, &mut Find { subqueries: 0 }).is_break()
}

fn is_named(function: &Function, name: &str) -> bool {
    match function.name.0.as_slice() {
        [part] => part.as_ident().is_some_and(|ident| ident.value.eq_ignore_ascii_case(name)),
        _ => false,
    }
}

impl VisitorMut for Semantics {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &mut Statement) -> ControlFlow<()> {
        match statement {
            Statement::Update(update) => {
                update.optimizer_hint = None;
                self.table(&mut update.table);
                if let Some(selection) = &mut update.selection {
                    self.to_bool(selection);
                }
                update.assignments.iter_mut().for_each(|a| self.to_value(&mut a.value));
            }
            Statement::Delete(delete) => {
                delete.optimizer_hint = None;
                let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = &mut delete.from;
                from.iter_mut().for_each(|t| self.table(t));
                if let Some(using) = &mut delete.using {
                    using.iter_mut().for_each(|t| self.table(t));
                }
                delete.tables.iter_mut().for_each(quote_mixed_case_relation);
                if let Some(selection) = &mut delete.selection {
                    self.to_bool(selection);
                }
            }
            Statement::Insert(insert) => {
                insert.optimizer_hint = None;
                insert.priority = None;
                insert.assignments.iter_mut().for_each(|a| self.to_value(&mut a.value));
                if let TableObject::TableName(name) = &mut insert.table {
                    quote_mixed_case_relation(name);
                }
                if let Some(OnInsert::DuplicateKeyUpdate(assignments)) = &mut insert.on {
                    assignments.iter_mut().for_each(|a| self.to_value(&mut a.value));
                }
            }
            Statement::CreateTable(create) => {
                for option in create.columns.iter_mut().flat_map(|c| c.options.iter_mut()) {
                    self.column_option(&mut option.option);
                }
                for constraint in &mut create.constraints {
                    if let TableConstraint::Check(check) = constraint {
                        self.to_bool(&mut check.expr);
                    }
                }
            }
            Statement::AlterTable(alter) => {
                for operation in &mut alter.operations {
                    match operation {
                        AlterTableOperation::AddColumn { column_def, .. } => {
                            column_def.options.iter_mut().for_each(|o| self.column_option(&mut o.option))
                        }
                        AlterTableOperation::ModifyColumn { options, .. } | AlterTableOperation::ChangeColumn { options, .. } => {
                            options.iter_mut().for_each(|o| self.column_option(o))
                        }
                        _ => {}
                    }
                }
            }
            Statement::Drop { names, .. } => names.iter_mut().for_each(quote_mixed_case_relation),
            Statement::Truncate(truncate) => truncate.table_names.iter_mut().for_each(|t| quote_mixed_case_relation(&mut t.name)),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
        self.body(&mut query.body);
        if let SetExpr::Values(values) = query.body.as_mut() {
            values.rows.iter_mut().flatten().for_each(|e| self.to_value(e));
        }

        if let Some(LimitClause::OffsetCommaLimit { offset, limit }) = &mut query.limit_clause {
            query.limit_clause = Some(LimitClause::LimitOffset {
                limit: Some(take(limit)),
                offset: Some(Offset { value: take(offset), rows: OffsetRows::None }),
                limit_by: vec![],
            });
        }

        // "All of them", as MySQL's manual has it: more than PostgreSQL can count.
        if let Some(LimitClause::LimitOffset { limit, .. }) = &mut query.limit_clause {
            if limit.as_ref().is_some_and(|limit| limit.to_string().parse::<u128>().is_ok_and(|n| n > i64::MAX as u128)) {
                *limit = None;
            }
        }

        if let Some(order_by) = &mut query.order_by {
            if let OrderByKind::Expressions(exprs) = &mut order_by.kind {
                let aliases = match query.body.as_ref() {
                    SetExpr::Select(select) => select
                        .projection
                        .iter()
                        .filter_map(|item| match item {
                            SelectItem::ExprWithAlias { expr, alias } => Some((alias.value.clone(), expr.clone())),
                            _ => None,
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                exprs.retain(|e| !matches!(&e.expr, Expr::Value(v) if v.value == Value::Null));
                for item in exprs.iter_mut() {
                    // PostgreSQL knows a SELECT alias in ORDER BY only as a bare
                    // name, not inside an expression.
                    if !matches!(item.expr, Expr::Identifier(_)) {
                        substitute_aliases(&mut item.expr, &aliases);
                    }
                    self.to_value(&mut item.expr);
                }
                if exprs.is_empty() {
                    query.order_by = None;
                }
            }
        }
        // `LOCK IN SHARE MODE` is parsed as a lock clause and prints as FOR SHARE.
        ControlFlow::Continue(())
    }

    /// Decides, for each operand, whether it is a truth value or an ordinary one.
    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::BinaryOp { left, op, right } => {
                let logical = matches!(op, BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor)
                    || (matches!(op, BinaryOperator::StringConcat) && !self.pipes_as_concat);
                if logical {
                    self.to_bool(left);
                    self.to_bool(right);
                } else {
                    self.to_value(left);
                    self.to_value(right);
                }
            }
            Expr::UnaryOp { op: UnaryOperator::Not | UnaryOperator::BangNot, expr } => self.to_bool(expr),
            Expr::UnaryOp { expr, .. } => self.to_value(expr),
            Expr::IsTrue(e) | Expr::IsNotTrue(e) | Expr::IsFalse(e) | Expr::IsNotFalse(e) | Expr::IsUnknown(e) | Expr::IsNotUnknown(e) => self.to_bool(e),
            Expr::InList { expr, list, .. } => {
                self.to_value(expr);
                list.iter_mut().for_each(|e| self.to_value(e));
            }
            Expr::Between { expr, low, high, .. } => {
                self.to_value(expr);
                self.to_value(low);
                self.to_value(high);
            }
            Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } | Expr::RLike { expr, pattern, .. } => {
                self.to_value(expr);
                self.to_value(pattern);
            }
            Expr::Cast { expr: inner, data_type, .. } => {
                // The casts this pass itself adds take a boolean operand.
                if !matches!(data_type, DataType::Int(None)) {
                    self.to_value(inner);
                }
            }
            Expr::Convert { expr, .. } | Expr::Collate { expr, .. } => self.to_value(expr),
            Expr::Tuple(items) => items.iter_mut().for_each(|e| self.to_value(e)),
            Expr::Case { operand, conditions, else_result, .. } => {
                for when in conditions.iter_mut() {
                    if operand.is_some() {
                        self.to_value(&mut when.condition);
                    } else {
                        self.to_bool(&mut when.condition);
                    }
                    self.to_value(&mut when.result);
                }
                if let Some(operand) = operand {
                    self.to_value(operand);
                }
                if let Some(result) = else_result {
                    self.to_value(result);
                }
            }
            Expr::Function(function) => {
                let is_if = is_named(function, "IF");
                let is_truth = is_named(function, "mw_truth");
                if let FunctionArguments::List(list) = &mut function.args {
                    for (idx, arg) in list.args.iter_mut().enumerate() {
                        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(arg)) = arg {
                            if is_if && idx == 0 {
                                self.to_bool(arg);
                            } else if !is_truth {
                                self.to_value(arg);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    /// Rewrites the node itself, its operands already being in PostgreSQL form.
    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
        match expr {
            Expr::BinaryOp { .. } => self.binary_op(expr),
            Expr::UnaryOp { op: op @ UnaryOperator::BangNot, expr: inner } => {
                *op = UnaryOperator::Not;
                *inner = Box::new(nested(take(inner)));
                *expr = nested(take(expr));
            }
            Expr::RLike { negated, expr: subject, pattern, .. } => {
                let op = if *negated { BinaryOperator::PGRegexNotIMatch } else { BinaryOperator::PGRegexIMatch };
                *expr = nested(binary(mw_text(take(subject)), op, regex_pattern(take(pattern))));
            }
            Expr::InList { expr: subject, list, negated } => {
                // PostgreSQL settles on one type for the whole list; MySQL compares
                // each member on its own terms.
                let strings = list.iter().any(is_string_literal);
                let numbers = list.iter().any(is_number_literal);
                if strings && numbers && !matches!(subject.as_ref(), Expr::Tuple(_)) {
                    let alternatives = list
                        .iter()
                        .map(|item| binary(subject.as_ref().clone(), BinaryOperator::Eq, item.clone()))
                        .reduce(|a, b| binary(a, BinaryOperator::Or, b))
                        .expect("list is not empty");
                    let alternatives = nested(alternatives);
                    *expr = if *negated {
                        nested(Expr::UnaryOp { op: UnaryOperator::Not, expr: Box::new(alternatives) })
                    } else {
                        alternatives
                    };
                }
            }
            Expr::Like { pattern, .. } | Expr::ILike { pattern, .. } if !is_string_literal(pattern) && !is_placeholder(pattern) => **pattern = mw_text(take(pattern)),
            Expr::MatchAgainst { .. } => *expr = fulltext_match(expr, false),
            Expr::Collate { expr: inner, .. } => *expr = take(inner),
            Expr::Prefixed { value: inner, prefix } if prefix.value.starts_with('_') => *expr = take(inner),
            Expr::Convert { expr: inner, data_type, .. } => {
                *expr = match data_type.take() {
                    Some(data_type) => mysql_cast(take(inner), data_type),
                    None => mw_text(take(inner)),
                };
            }
            Expr::Cast { expr: inner, data_type, kind: CastKind::Cast, .. } => {
                if !matches!(data_type, DataType::Int(None) | DataType::Text | DataType::Boolean | DataType::Integer(None)) {
                    *expr = mysql_cast(take(inner), data_type.clone());
                }
            }
            Expr::Extract { field, expr: inner, .. } => {
                let field = field.to_string().to_ascii_lowercase();
                *expr = call("mw_part", vec![string(&field), call("mw_ts", vec![take(inner)])]);
            }
            Expr::Substring { expr: inner, substring_from, substring_for, .. } => {
                let mut args = vec![mw_str(take(inner))];
                args.push(substring_from.take().map(|e| mw_int(*e)).unwrap_or_else(|| number(1)));
                if let Some(length) = substring_for.take() {
                    args.push(mw_int(*length));
                }
                *expr = call("mw_substr", args);
            }
            Expr::Trim { expr: inner, .. } => {
                let subject = take(inner);
                **inner = mw_text(subject);
            }
            Expr::Position { expr: needle, r#in: haystack } => {
                *expr = call("mw_locate", vec![mw_text(take(needle)), mw_text(take(haystack))]);
            }
            Expr::Case { conditions, else_result, .. } => {
                let mut results = conditions.iter_mut().map(|w| &mut w.result).collect::<Vec<_>>();
                results.extend(else_result.as_deref_mut());
                unify_branches(results);
            }
            Expr::Function(_) if self.functions => function_call(expr),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

/// `MATCH (a, b) AGAINST ('words' [IN BOOLEAN MODE])` with PostgreSQL's text search.
fn fulltext_match(expr: &Expr, relevance: bool) -> Expr {
    let Expr::MatchAgainst { columns, match_value, opt_search_modifier } = expr else {
        return expr.clone();
    };
    let columns = columns.iter().map(ToString::to_string).collect::<Vec<_>>();
    let document = crate::ddl::fulltext_document(&columns);
    let words = match match_value {
        Value::SingleQuotedString(text) | Value::DoubleQuotedString(text) => string(text).to_string(),
        other => other.to_string(),
    };
    let query = if opt_search_modifier.as_ref().is_some_and(|m| m.to_string().contains("BOOLEAN")) {
        // Its syntax for required, excluded and quoted terms is close to MySQL's.
        format!("websearch_to_tsquery('simple', translate({words}, '+*()~<>@', ''))")
    } else {
        // In natural language mode any of the words may match.
        format!("replace(plainto_tsquery('simple', {words})::text, '&', '|')::tsquery")
    };
    raw(if relevance { format!("ts_rank({document}, {query})") } else { format!("mw_truth({document} @@ {query})") })
}

/// POSIX and MySQL regular expressions agree apart from word boundaries.
fn regex_pattern(pattern: Expr) -> Expr {
    match literal_text(&pattern) {
        Some(text) => string(&text.replace("\\b", "\\y")),
        None => mw_text(pattern),
    }
}

/// CASE, IF and COALESCE branches must share a type in PostgreSQL. In MySQL a string
/// branch makes the result a string, so when one branch is a string that could not be
/// a number, the others are converted to match.
fn unify_branches(branches: Vec<&mut Expr>) {
    let is_text = |expr: &Expr| match literal_text(expr) {
        Some(text) => text.trim().parse::<f64>().is_err() && !looks_like_date(text),
        None => is_text_call(expr),
    };
    if !branches.iter().any(|b| is_text(b)) || branches.iter().all(|b| is_text(b) || is_string_literal(b)) {
        return;
    }
    for branch in branches {
        let is_null = matches!(branch, Expr::Value(v) if v.value == Value::Null);
        if !is_null && !is_string_literal(branch) && !is_text_call(branch) {
            *branch = mw_text(take(branch));
        }
    }
}

fn looks_like_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 8 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[4] == b'-'
}

fn is_text_call(expr: &Expr) -> bool {
    const TEXT: &[&str] = &[
        "mw_text", "mw_substr", "mw_left", "mw_right", "mw_lpad", "mw_rpad", "mw_concat_ws", "mw_date_format", "mw_substring_index", "mw_format",
        "lower", "upper", "replace", "reverse", "mw_repeat", "mw_elt", "mw_quote", "mw_hex", "mw_md5", "mw_sha1", "string_agg",
    ];
    match expr {
        Expr::Function(f) => TEXT.iter().any(|name| is_named(f, name)),
        Expr::Cast { data_type: DataType::Text, .. } | Expr::Trim { .. } => true,
        Expr::Nested(inner) => is_text_call(inner),
        Expr::BinaryOp { op: BinaryOperator::StringConcat, .. } => true,
        _ => false,
    }
}

/// The value of a literal that a BIGINT UNSIGNED can hold and PostgreSQL's bigint cannot.
fn above_bigint(expr: &Expr) -> Option<u64> {
    let text = match literal_text(expr) {
        Some(text) => text.trim().to_string(),
        None if is_number_literal(expr) => expr.to_string(),
        None => return None,
    };
    let digits = text.chars().take_while(char::is_ascii_digit).collect::<String>();
    // Too many digits even for that: MySQL settles for the largest value.
    let value = if digits.is_empty() { return None } else { digits.parse().unwrap_or(u64::MAX) };
    (value > i64::MAX as u64).then_some(value)
}

fn mysql_cast(expr: Expr, data_type: DataType) -> Expr {
    match data_type {
        DataType::Unsigned | DataType::UnsignedInteger if above_bigint(&expr).is_some() => {
            let value = above_bigint(&expr).unwrap_or_default();
            cast(number(value), DataType::Numeric(ExactNumberInfo::PrecisionAndScale(20, 0)))
        }
        DataType::Signed | DataType::SignedInteger | DataType::Unsigned | DataType::UnsignedInteger => {
            if matches!(&expr, Expr::Value(v) if matches!(&v.value, Value::Number(n, _) if !n.to_string().contains(['.', 'e', 'E']))) {
                cast(expr, DataType::BigInt(None))
            } else {
                call("mw_bigint", vec![expr])
            }
        }
        DataType::Char(None) | DataType::Varchar(None) | DataType::Nvarchar(None) => mw_text(expr),
        DataType::Char(Some(length)) | DataType::Varchar(Some(length)) => {
            let digits = length.to_string().chars().take_while(char::is_ascii_digit).collect::<String>();
            call("mw_left", vec![mw_text(expr), number(digits)])
        }
        DataType::Binary(None) | DataType::Varbinary(None) => mw_str(expr),
        DataType::Binary(Some(length)) => call("mw_left", vec![mw_str(expr), number(length)]),
        DataType::Decimal(info) | DataType::Dec(info) | DataType::Numeric(info) => {
            let info = match info {
                ExactNumberInfo::None => ExactNumberInfo::Precision(10),
                other => other,
            };
            cast(call("mw_num", vec![expr]), DataType::Numeric(info))
        }
        DataType::Double(_) | DataType::DoublePrecision | DataType::Float(_) | DataType::Real => {
            cast(call("mw_num", vec![expr]), DataType::DoublePrecision)
        }
        DataType::Date => cast(call("mw_ts", vec![expr]), DataType::Date),
        DataType::Datetime(precision) => {
            cast(call("mw_ts", vec![expr]), DataType::Timestamp(Some(precision.unwrap_or(0)), sqlparser::ast::TimezoneInfo::None))
        }
        DataType::Time(precision, zone) => cast(call("mw_ts", vec![expr]), DataType::Time(Some(precision.unwrap_or(0)), zone)),
        DataType::JSON => call("mw_json", vec![expr]),
        other => cast(expr, other),
    }
}

impl Semantics {
    fn binary_op(&self, expr: &mut Expr) {
        let Expr::BinaryOp { left, op, right } = expr else { return };
        // `date ± INTERVAL n unit`
        if matches!(op, BinaryOperator::Plus | BinaryOperator::Minus) {
            let negative = matches!(op, BinaryOperator::Minus);
            if matches!(right.as_ref(), Expr::Interval(_)) {
                *expr = add_interval(take(left), take(right), negative);
                return;
            }
            if !negative && matches!(left.as_ref(), Expr::Interval(_)) {
                *expr = add_interval(take(right), take(left), false);
                return;
            }
        }
        // PostgreSQL allows a subquery of several columns on the right only.
        let rows = matches!(left.as_ref(), Expr::Subquery(q) if matches!(q.body.as_ref(), SetExpr::Select(s) if s.projection.len() > 1));
        if rows && !matches!(right.as_ref(), Expr::Subquery(_)) {
            let swapped = match op {
                BinaryOperator::Lt => Some(BinaryOperator::Gt),
                BinaryOperator::LtEq => Some(BinaryOperator::GtEq),
                BinaryOperator::Gt => Some(BinaryOperator::Lt),
                BinaryOperator::GtEq => Some(BinaryOperator::LtEq),
                BinaryOperator::Eq | BinaryOperator::NotEq => Some(op.clone()),
                _ => None,
            };
            if let Some(swapped) = swapped {
                std::mem::swap(left, right);
                *op = swapped;
            }
            return;
        }
        let rewritten = match op {
            BinaryOperator::Divide => call("mw_div", vec![take(left), take(right)]),
            BinaryOperator::Modulo => call("mw_mod", vec![take(left), take(right)]),
            BinaryOperator::MyIntegerDivide => call("mw_idiv", vec![take(left), take(right)]),
            BinaryOperator::Spaceship => nested(Expr::IsNotDistinctFrom(Box::new(take(left)), Box::new(take(right)))),
            BinaryOperator::Xor => nested(binary(nested(take(left)), BinaryOperator::NotEq, nested(take(right)))),
            BinaryOperator::BitwiseXor => nested(binary(take(left), BinaryOperator::PGBitwiseXor, take(right))),
            BinaryOperator::StringConcat if !self.pipes_as_concat => nested(binary(take(left), BinaryOperator::Or, take(right))),
            BinaryOperator::StringConcat => binary(mw_text(take(left)), BinaryOperator::StringConcat, mw_text(take(right))),
            BinaryOperator::Regexp => nested(binary(mw_text(take(left)), BinaryOperator::PGRegexIMatch, regex_pattern(take(right)))),
            BinaryOperator::Arrow => call("mw_json_extract", vec![call("mw_json", vec![take(left)]), take(right)]),
            BinaryOperator::LongArrow => call(
                "mw_json_unquote",
                vec![call("mw_json_extract", vec![call("mw_json", vec![take(left)]), take(right)])],
            ),
            _ => return,
        };
        *expr = rewritten;
    }
}

/// `n unit` as a PostgreSQL interval, and whether it only moves whole days.
fn interval_sql(interval: Expr, negative: bool) -> (Expr, bool) {
    let Expr::Interval(interval) = interval else { return (interval, false) };
    let unit = interval.leading_field.as_ref().map(|f| f.to_string().to_ascii_lowercase()).unwrap_or_else(|| "day".into());
    let amount = *interval.value;
    let sign = if negative { "-" } else { "" };
    let days = matches!(unit.as_str(), "day" | "week" | "month" | "quarter" | "year");
    let unit_sql = match unit.as_str() {
        "quarter" => "3 month".to_string(),
        other => format!("1 {other}"),
    };
    let amount = match literal_text(&amount) {
        Some(text) => {
            let trimmed = text.trim();
            let end = trimmed.char_indices().take_while(|(i, c)| c.is_ascii_digit() || *c == '.' || (*i == 0 && (*c == '-' || *c == '+'))).count();
            let numeric = &trimmed[..end];
            if numeric.is_empty() { "0".to_string() } else { numeric.to_string() }
        }
        None if is_number_literal(&amount) => amount.to_string(),
        None => format!("mw_num({amount})::double precision"),
    };
    // Months and days are whole in MySQL; only seconds may be fractional.
    let amount = if unit == "second" { format!("({amount})") } else { format!("round({amount})") };
    (raw(format!("({sign}{amount} * interval '{unit_sql}')")), days)
}

fn add_interval(date: Expr, interval: Expr, negative: bool) -> Expr {
    let (interval, days) = interval_sql(interval, negative);
    let date = if is_placeholder(&date) { cast(date, DataType::Text) } else { date };
    call(if days { "mw_date_add_days" } else { "mw_date_add" }, vec![date, interval])
}

/// How each argument of a renamed function is converted. The last letter applies to
/// any further arguments.
///
/// `t` text, `s` text or binary, `i` integer, `d` timestamp, `n` number,
/// `f` double, `j` JSON, `b` bigint, `.` unchanged.
const FUNCTIONS: &[(&str, &str, &str)] = &[
    ("LENGTH", "octet_length", "s"),
    ("OCTET_LENGTH", "octet_length", "s"),
    ("CHAR_LENGTH", "char_length", "t"),
    ("CHARACTER_LENGTH", "char_length", "t"),
    ("BIT_LENGTH", "bit_length", "s"),
    ("LCASE", "lower", "t"),
    ("LOWER", "lower", "t"),
    ("UCASE", "upper", "t"),
    ("UPPER", "upper", "t"),
    ("LEFT", "mw_left", "si"),
    ("RIGHT", "mw_right", "si"),
    ("LPAD", "mw_lpad", "tit"),
    ("RPAD", "mw_rpad", "tit"),
    ("LTRIM", "ltrim", "t"),
    ("RTRIM", "rtrim", "t"),
    ("REPEAT", "mw_repeat", "ti"),
    ("REPLACE", "replace", "t"),
    ("REVERSE", "reverse", "t"),
    ("SUBSTR", "mw_substr", "si"),
    ("SUBSTRING", "mw_substr", "si"),
    ("MID", "mw_substr", "si"),
    ("INSTR", "mw_instr", "t"),
    ("LOCATE", "mw_locate", "tti"),
    ("SUBSTRING_INDEX", "mw_substring_index", "tti"),
    ("CONCAT_WS", "mw_concat_ws", "t"),
    ("FIELD", "mw_field", "t"),
    ("ELT", "mw_elt", "it"),
    ("FIND_IN_SET", "mw_find_in_set", "t"),
    ("STRCMP", "mw_strcmp", "t"),
    ("ASCII", "mw_ascii", "t"),
    ("ORD", "mw_ascii", "t"),
    ("CHAR", "mw_char", "i"),
    ("QUOTE", "mw_quote", "t"),
    ("INSERT", "mw_insert", "tiit"),
    ("HEX", "mw_hex", "."),
    ("UNHEX", "mw_unhex", "t"),
    ("MD5", "mw_md5", "s"),
    ("SHA1", "mw_sha1", "s"),
    ("SHA", "mw_sha1", "s"),
    ("CONV", "mw_conv", "tii"),
    ("INET_ATON", "mw_inet_aton", "t"),
    ("INET_NTOA", "mw_inet_ntoa", "."),
    ("SLEEP", "mw_sleep", "f"),
    ("GET_LOCK", "mw_get_lock", "tf"),
    ("RELEASE_LOCK", "mw_release_lock", "t"),
    ("RELEASE_ALL_LOCKS", "mw_release_all_locks", "t"),
    ("IS_FREE_LOCK", "mw_is_free_lock", "t"),
    ("IS_USED_LOCK", "mw_is_used_lock", "t"),
    ("ROUND", "mw_round", "ni"),
    ("TRUNCATE", "mw_truncate", "ni"),
    ("FORMAT", "mw_format", "nit"),
    ("MAKE_SET", "mw_make_set", "bt"),
    ("EXPORT_SET", "mw_export_set", "bttti"),
    ("CRC32", "mw_crc32", "s"),
    ("TO_BASE64", "mw_to_base64", "s"),
    ("FROM_BASE64", "mw_from_base64", "t"),
    ("SHA2", "mw_sha2", "si"),
    ("BIT_COUNT", "mw_bit_count", "b"),
    ("CHARSET", "mw_charset", "s"),
    ("REGEXP_REPLACE", "mw_regexp_replace", "t"),
    ("REGEXP_SUBSTR", "mw_regexp_substr", "t"),
    ("REGEXP_INSTR", "mw_regexp_instr", "t"),
    ("REGEXP_LIKE", "mw_regexp_like", "t"),
    ("MOD", "mw_mod", "."),
    ("LN", "mw_ln", "f"),
    ("LOG", "mw_log", "f"),
    ("LOG2", "mw_log2", "f"),
    ("LOG10", "mw_log10", "f"),
    ("SQRT", "mw_sqrt", "f"),
    ("ACOS", "mw_acos", "f"),
    ("ASIN", "mw_asin", "f"),
    ("ATAN", "mw_atan", "f"),
    ("ATAN2", "atan2", "f"),
    ("POW", "power", "f"),
    ("POWER", "power", "f"),
    ("EXP", "exp", "f"),
    ("ABS", "abs", "n"),
    ("SIGN", "sign", "n"),
    ("CEIL", "ceil", "n"),
    ("CEILING", "ceil", "n"),
    ("FLOOR", "floor", "n"),
    ("STD", "stddev_pop", "n"),
    ("STDDEV", "stddev_pop", "n"),
    ("VARIANCE", "var_pop", "n"),
    ("WEEK", "mw_week", "di"),
    ("YEARWEEK", "mw_yearweek", "di"),
    ("LAST_DAY", "mw_last_day", "d"),
    ("FROM_DAYS", "mw_from_days", "."),
    ("DATEDIFF", "mw_datediff", "d"),
    ("TIMEDIFF", "mw_timediff", "d"),
    ("DATE_FORMAT", "mw_date_format", "dt"),
    ("TIME_FORMAT", "mw_date_format", "dt"),
    ("TIME_TO_SEC", "mw_time_to_sec", "d"),
    ("SEC_TO_TIME", "mw_sec_to_time", "f"),
    ("MAKEDATE", "mw_makedate", "i"),
    ("MAKETIME", "mw_maketime", "iif"),
    ("PERIOD_ADD", "mw_period_add", "i"),
    ("PERIOD_DIFF", "mw_period_diff", "i"),
    ("CONVERT_TZ", "mw_convert_tz", "dt"),
    ("JSON_EXTRACT", "mw_json_extract", "jt"),
    ("JSON_UNQUOTE", "mw_json_unquote", "."),
    ("JSON_LENGTH", "mw_json_length", "jt"),
    ("JSON_TYPE", "mw_json_type", "j"),
    ("JSON_VALID", "mw_json_valid", "."),
    ("JSON_CONTAINS", "mw_json_contains", "jjt"),
    ("JSON_KEYS", "mw_json_keys", "jt"),
    ("JSON_ARRAYAGG", "jsonb_agg", "."),
    ("JSON_OBJECTAGG", "jsonb_object_agg", "."),
    ("JSON_ARRAY", "jsonb_build_array", "."),
    ("JSON_OBJECT", "jsonb_build_object", "."),
];

/// Functions reading one field of a date.
const DATE_PARTS: &[(&str, &str)] = &[
    ("YEAR", "year"),
    ("QUARTER", "quarter"),
    ("MONTH", "month"),
    ("DAY", "day"),
    ("DAYOFMONTH", "day"),
    ("DAYOFYEAR", "doy"),
    ("DAYOFWEEK", "dayofweek"),
    ("WEEKDAY", "weekday"),
    ("WEEKOFYEAR", "week"),
    ("HOUR", "hour"),
    ("MINUTE", "minute"),
    ("SECOND", "second"),
    ("MICROSECOND", "microsecond"),
    ("TO_DAYS", "to_days"),
];

fn convert_argument(kind: u8, arg: Expr) -> Expr {
    match kind {
        b't' => mw_text(arg),
        b's' => mw_str(arg),
        b'i' => mw_int(arg),
        b'd' => call("mw_ts", vec![if is_placeholder(&arg) { cast(arg, DataType::Text) } else { arg }]),
        b'n' if is_number_literal(&arg) => arg,
        b'n' => call("mw_num", vec![arg]),
        b'f' => cast(call("mw_num", vec![arg]), DataType::DoublePrecision),
        b'j' => call("mw_json", vec![arg]),
        b'b' => call("mw_bigint", vec![arg]),
        _ => arg,
    }
}

fn function_call(expr: &mut Expr) {
    let Expr::Function(function) = expr else { return };
    let [part] = function.name.0.as_slice() else { return };
    let Some(ident) = part.as_ident() else { return };
    let name = ident.value.to_ascii_uppercase();
    if name.starts_with("MW_") {
        return;
    }

    // CURRENT_TIMESTAMP and friends may be written without parentheses.
    let args = match &function.args {
        FunctionArguments::None => Vec::new(),
        FunctionArguments::List(list) => {
            let mut args = Vec::with_capacity(list.args.len());
            for arg in &list.args {
                match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(arg)) => args.push(arg.clone()),
                    _ => return, // COUNT(*)
                }
            }
            args
        }
        FunctionArguments::Subquery(_) => return,
    };

    if let Some((_, target, kinds)) = FUNCTIONS.iter().find(|(mysql, ..)| *mysql == name) {
        let kinds = kinds.as_bytes();
        let converted = args
            .into_iter()
            .enumerate()
            .map(|(idx, arg)| FunctionArg::Unnamed(FunctionArgExpr::Expr(convert_argument(kinds[idx.min(kinds.len() - 1)], arg))))
            .collect();
        // Rewritten in place so DISTINCT and OVER survive on aggregates.
        function.name = ObjectName::from(vec![Ident::new(*target)]);
        if let FunctionArguments::List(list) = &mut function.args {
            list.args = converted;
        }
        return;
    }
    if let Some((_, part)) = DATE_PARTS.iter().find(|(mysql, _)| *mysql == name) {
        if let [date] = args.as_slice() {
            *expr = call("mw_part", vec![string(part), convert_argument(b'd', date.clone())]);
        }
        return;
    }

    let mut args = args;
    let rewritten = match (name.as_str(), args.len()) {
        ("NOW" | "SYSDATE" | "CURRENT_TIMESTAMP" | "LOCALTIME" | "LOCALTIMESTAMP", 0 | 1) => call("mw_now", args),
        ("CURDATE" | "CURRENT_DATE", 0) => raw("CURRENT_DATE"),
        ("CURTIME" | "CURRENT_TIME", 0) => cast(call("mw_now", vec![]), DataType::Time(None, sqlparser::ast::TimezoneInfo::None)),
        ("UTC_TIMESTAMP", _) => call("mw_utc_now", vec![]),
        ("UTC_DATE", 0) => cast(call("mw_utc_now", vec![]), DataType::Date),
        ("UTC_TIME", _) => cast(call("mw_utc_now", vec![]), DataType::Time(None, sqlparser::ast::TimezoneInfo::None)),
        ("DATE", 1) => cast(convert_argument(b'd', args.remove(0)), DataType::Date),
        ("TIME", 1) => cast(convert_argument(b'd', args.remove(0)), DataType::Time(Some(0), sqlparser::ast::TimezoneInfo::None)),
        ("TIMESTAMP", 1) => convert_argument(b'd', args.remove(0)),
        ("DAYNAME" | "MONTHNAME", 1) => {
            let format = if name == "DAYNAME" { "%W" } else { "%M" };
            call("mw_date_format", vec![convert_argument(b'd', args.remove(0)), string(format)])
        }
        ("DATE_ADD" | "ADDDATE" | "DATE_SUB" | "SUBDATE", 2) => {
            let negative = name.ends_with("SUB") || name.starts_with("SUB");
            let interval = args.remove(1);
            let interval = match interval {
                interval @ Expr::Interval(_) => interval,
                // ADDDATE(date, n) counts days.
                days => Expr::Interval(sqlparser::ast::Interval {
                    value: Box::new(days),
                    leading_field: Some(sqlparser::ast::DateTimeField::Day),
                    leading_precision: None,
                    last_field: None,
                    fractional_seconds_precision: None,
                }),
            };
            add_interval(args.remove(0), interval, negative)
        }
        ("TIMESTAMPDIFF", 3) => {
            let unit = args.remove(0).to_string().trim_start_matches("SQL_TSI_").to_ascii_lowercase();
            let to = convert_argument(b'd', args.remove(1));
            let from = convert_argument(b'd', args.remove(0));
            call("mw_timestampdiff", vec![string(&unit), from, to])
        }
        ("TIMESTAMPADD", 3) => {
            let unit = args.remove(0).to_string().trim_start_matches("SQL_TSI_").to_ascii_lowercase();
            let amount = args.remove(0);
            let unit = if unit == "quarter" { "3 month".to_string() } else { format!("1 {unit}") };
            call("mw_date_add", vec![args.remove(0), raw(format!("(mw_num({amount})::double precision * interval '{unit}')"))])
        }
        ("STR_TO_DATE", 2) => {
            // The result is a DATE, a TIME or a DATETIME depending on the format.
            let kind = literal_text(&args[1]).map(|f| {
                (["%H", "%h", "%i", "%s", "%S", "%T", "%r", "%k", "%l", "%I", "%f", "%p"].iter().any(|s| f.contains(s)),
                 ["%Y", "%y", "%m", "%d", "%c", "%e", "%M", "%b", "%D", "%j"].iter().any(|s| f.contains(s)))
            });
            let parsed = call("mw_str_to_date", args.into_iter().map(mw_text).collect());
            match kind {
                Some((false, true)) => cast(parsed, DataType::Date),
                Some((true, false)) => cast(parsed, DataType::Time(None, sqlparser::ast::TimezoneInfo::None)),
                _ => parsed,
            }
        }
        ("UNIX_TIMESTAMP", 0) => call("mw_unix_timestamp", vec![]),
        ("UNIX_TIMESTAMP", 1) => call("mw_unix_timestamp", vec![convert_argument(b'd', args.remove(0))]),
        ("FROM_UNIXTIME", 1) => call("mw_from_unixtime", vec![convert_argument(b'f', args.remove(0))]),
        ("FROM_UNIXTIME", 2) => {
            let format = mw_text(args.remove(1));
            call("mw_date_format", vec![call("mw_from_unixtime", vec![convert_argument(b'f', args.remove(0))]), format])
        }
        ("CONCAT", 1) => mw_text(args.remove(0)),
        // Unlike PostgreSQL's concat(), a NULL argument makes the result NULL.
        ("CONCAT", _) if !args.is_empty() => nested(
            args.into_iter()
                .map(mw_text)
                .reduce(|a, b| binary(a, BinaryOperator::StringConcat, b))
                .expect("not empty"),
        ),
        ("SPACE", 1) => call("mw_repeat", vec![string(" "), mw_int(args.remove(0))]),
        ("BIN" | "OCT", 1) => {
            let base = if name == "BIN" { 2 } else { 8 };
            call("mw_conv", vec![mw_text(args.remove(0)), number(10), number(base)])
        }
        ("ISNULL", 1) => cast(nested(Expr::IsNull(Box::new(args.remove(0)))), DataType::Int(None)),
        ("IFNULL" | "COALESCE" | "NVL", n) if n >= 1 => {
            unify_branches(args.iter_mut().collect());
            call("COALESCE", args)
        }
        ("IF", 3) => {
            let mut branches = args.split_off(1);
            unify_branches(branches.iter_mut().collect());
            let otherwise = branches.remove(1);
            Expr::Case {
                case_token: AttachedToken::empty(),
                end_token: AttachedToken::empty(),
                operand: None,
                conditions: vec![CaseWhen { condition: args.remove(0), result: branches.remove(0) }],
                else_result: Some(Box::new(otherwise)),
            }
        }
        // NULL if any argument is; PostgreSQL ignores NULLs here.
        ("GREATEST" | "LEAST", _) if args.iter().any(|a| matches!(a, Expr::Value(v) if v.value == Value::Null)) => value(Value::Null),
        ("GREATEST" | "LEAST", n) if n >= 2 => {
            let any_null = args
                .iter()
                .filter(|a| !matches!(a, Expr::Value(_)) && !matches!(a, Expr::Function(f) if f.over.is_some()))
                .map(|a| Expr::IsNull(Box::new(a.clone())))
                .reduce(|a, b| binary(a, BinaryOperator::Or, b));
            let extreme = call(&name, args);
            match any_null {
                Some(condition) => Expr::Case {
                    case_token: AttachedToken::empty(),
                    end_token: AttachedToken::empty(),
                    operand: None,
                    conditions: vec![CaseWhen { condition, result: value(Value::Null) }],
                    else_result: Some(Box::new(extreme)),
                },
                None => extreme,
            }
        }
        ("ADDTIME" | "SUBTIME", 2) => {
            let sign = if name == "ADDTIME" { 1 } else { -1 };
            let amount = mw_text(args.remove(1));
            call("mw_addtime", vec![args.remove(0), amount, number(sign)])
        }
        ("COLLATION", 1) => raw("'utf8mb4_general_ci'"),
        ("COERCIBILITY", 1) => number(if is_string_literal(&args[0]) { 4 } else { 2 }),
        ("ANY_VALUE", 1) => args.remove(0),
        ("RAND", _) => call("random", vec![]),
        ("UUID", 0) => mw_text_cast(call("gen_random_uuid", vec![])),
        ("BENCHMARK", 2) => number(0),
        ("PI", 0) => raw("round(pi()::numeric, 6)"),
        ("JSON_SET" | "JSON_INSERT" | "JSON_REPLACE", n) if n >= 3 && n % 2 == 1 => {
            let mode = name.trim_start_matches("JSON_").to_ascii_lowercase();
            let mut document = call("mw_json", vec![args.remove(0)]);
            while args.len() >= 2 {
                let path = args.remove(0);
                let item = args.remove(0);
                let item = if is_string_literal(&item) { cast(item, DataType::Text) } else { item };
                document = call("mw_json_set", vec![document, path, call("to_jsonb", vec![item]), string(&mode)]);
            }
            document
        }
        ("JSON_REMOVE", n) if n >= 2 => {
            let document = call("mw_json", vec![args.remove(0)]);
            args.into_iter().fold(document, |document, path| call("mw_json_remove", vec![document, path]))
        }
        ("GROUP_CONCAT", n) if n >= 1 => {
            if let Some(aggregate) = group_concat(function, args) {
                aggregate
            } else {
                return;
            }
        }
        _ => return,
    };
    *expr = rewritten;
}

fn mw_text_cast(expr: Expr) -> Expr {
    cast(expr, DataType::Text)
}

/// `GROUP_CONCAT([DISTINCT] a, b ORDER BY c SEPARATOR s)` as `string_agg`.
fn group_concat(function: &Function, args: Vec<Expr>) -> Option<Expr> {
    let FunctionArguments::List(list) = &function.args else { return None };
    let mut separator = ",".to_string();
    let mut order: Vec<OrderByExpr> = Vec::new();
    for clause in &list.clauses {
        match clause {
            FunctionArgumentClause::Separator(Value::SingleQuotedString(s) | Value::DoubleQuotedString(s)) => separator = s.clone(),
            FunctionArgumentClause::OrderBy(exprs) => order = exprs.clone(),
            _ => return None,
        }
    }
    let distinct = matches!(list.duplicate_treatment, Some(DuplicateTreatment::Distinct));
    let single = args.len() == 1;
    let subject = args.first().cloned();
    let text = args
        .into_iter()
        .map(mw_text)
        .reduce(|a, b| binary(a, BinaryOperator::StringConcat, b))?;
    // With DISTINCT, PostgreSQL can only order by the aggregated expression itself.
    if distinct {
        let ascending = order.first().and_then(|o| o.options.asc);
        order = match order.first() {
            Some(first) if single && Some(&first.expr) == subject.as_ref() => {
                let mut by = first.clone();
                by.expr = text.clone();
                by.options.asc = ascending;
                vec![by]
            }
            _ => Vec::new(),
        };
    }
    let mut aggregate = function.clone();
    aggregate.name = ObjectName::from(vec![Ident::new("string_agg")]);
    aggregate.args = FunctionArguments::List(FunctionArgumentList {
        duplicate_treatment: distinct.then_some(DuplicateTreatment::Distinct),
        args: vec![
            FunctionArg::Unnamed(FunctionArgExpr::Expr(text)),
            FunctionArg::Unnamed(FunctionArgExpr::Expr(string(&separator))),
        ],
        clauses: if order.is_empty() { vec![] } else { vec![FunctionArgumentClause::OrderBy(order)] },
    });
    Some(Expr::Function(aggregate))
}

// ---------------------------------------------------------------------------
// Statements PostgreSQL has no equivalent form for
// ---------------------------------------------------------------------------

fn relation_and_alias(factor: &TableFactor) -> Option<(String, String)> {
    let TableFactor::Table { name, alias, .. } = factor else { return None };
    let last = name.0.last()?.as_ident()?;
    let alias = alias.as_ref().map(|a| a.name.to_string()).unwrap_or_else(|| last.to_string());
    Some((name.to_string(), alias))
}

fn every_table(tables: &[TableWithJoins]) -> Vec<(String, String)> {
    fn walk(table: &TableWithJoins, out: &mut Vec<(String, String)>) {
        for factor in std::iter::once(&table.relation).chain(table.joins.iter().map(|j| &j.relation)) {
            match factor {
                TableFactor::NestedJoin { table_with_joins, .. } => walk(table_with_joins, out),
                factor => out.extend(relation_and_alias(factor)),
            }
        }
    }
    let mut out = Vec::new();
    tables.iter().for_each(|t| walk(t, &mut out));
    out
}

fn bare(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).trim_matches('`').trim_matches('"').to_string()
}

fn render_tail(selection: &Option<Expr>, order_by: &[OrderByExpr], limit: &Option<Expr>) -> String {
    let mut tail = String::new();
    if let Some(selection) = selection {
        tail.push_str(&format!(" WHERE {selection}"));
    }
    if !order_by.is_empty() {
        tail.push_str(&format!(" ORDER BY {}", order_by.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")));
    }
    if let Some(limit) = limit {
        tail.push_str(&format!(" LIMIT {limit}"));
    }
    tail
}

/// Multi-table and limited `UPDATE`s, by way of the target rows' `ctid`.
///
/// The rows and their new values are computed in a subquery, which can join and limit
/// however MySQL allows, and the UPDATE then only matches on the row address.
pub fn render_update(update: &Update, order_by: &[OrderByExpr]) -> Option<Result<String, MiddlewareError>> {
    let mut tables = vec![update.table.clone()];
    if let Some(sqlparser::ast::UpdateTableFromKind::BeforeSet(more) | sqlparser::ast::UpdateTableFromKind::AfterSet(more)) = &update.from {
        tables.extend(more.iter().cloned());
    }
    let joined = tables.len() > 1 || !update.table.joins.is_empty();
    if !joined && update.limit.is_none() && order_by.is_empty() {
        return None;
    }
    let known = every_table(&tables);
    let sources = tables.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");

    // Group the assignments by the table they write to.
    let mut targets: Vec<(usize, Vec<(String, &Expr)>)> = Vec::new();
    for Assignment { target, value } in &update.assignments {
        let AssignmentTarget::ColumnName(name) = target else {
            return Some(Err(MiddlewareError::Translation("tuple assignment is not supported in a multi-table UPDATE".into())));
        };
        let column = name.0.last().map(ToString::to_string).unwrap_or_default();
        let index = if name.0.len() > 1 {
            let qualifier = bare(&name.0[name.0.len() - 2].to_string());
            known.iter().position(|(_, alias)| bare(alias).eq_ignore_ascii_case(&qualifier))
        } else {
            Some(0)
        };
        let Some(index) = index else {
            return Some(Err(MiddlewareError::Translation(format!("[42P01] unknown table in UPDATE target `{name}`"))));
        };
        match targets.iter_mut().find(|(i, _)| *i == index) {
            Some((_, list)) => list.push((column, value)),
            None => targets.push((index, vec![(column, value)])),
        }
    }

    let tail = render_tail(&update.selection, order_by, &update.limit);
    if let [(index, assignments)] = targets.as_slice() {
        let (relation, alias) = &known[*index];
        let values = assignments.iter().enumerate().map(|(i, (_, v))| format!(", {v} AS mw_v{i}")).collect::<String>();
        let sets = assignments.iter().enumerate().map(|(i, (c, _))| format!("{c} = mw_rows.mw_v{i}")).collect::<Vec<_>>().join(", ");
        // One row may match several joined rows; MySQL updates it once.
        let distinct = if joined && order_by.is_empty() && update.limit.is_none() { format!("DISTINCT ON ({alias}.ctid) ") } else { String::new() };
        return Some(Ok(format!(
            "UPDATE {relation} AS mw_target SET {sets} FROM (SELECT {distinct}{alias}.ctid AS mw_ctid{values} FROM {sources}{tail}) AS mw_rows WHERE mw_target.ctid = mw_rows.mw_ctid"
        )));
    }

    // Several targets: compute everything once, then update each table from it.
    let mut columns = Vec::new();
    for (t, (index, assignments)) in targets.iter().enumerate() {
        columns.push(format!("{}.ctid AS mw_ctid{t}", known[*index].1));
        columns.extend(assignments.iter().enumerate().map(|(i, (_, v))| format!("{v} AS mw_v{t}_{i}")));
    }
    let mut sql = format!("WITH mw_rows AS MATERIALIZED (SELECT {} FROM {sources}{tail})", columns.join(", "));
    let count = targets.len();
    for (t, (index, assignments)) in targets.iter().enumerate() {
        let picked = (0..assignments.len()).map(|i| format!(", mw_v{t}_{i}")).collect::<String>();
        let sets = assignments.iter().enumerate().map(|(i, (c, _))| format!("{c} = mw_pick.mw_v{t}_{i}")).collect::<Vec<_>>().join(", ");
        let one = format!(
            "UPDATE {} AS mw_target SET {sets} FROM (SELECT DISTINCT ON (mw_ctid{t}) mw_ctid{t}{picked} FROM mw_rows) AS mw_pick WHERE mw_target.ctid = mw_pick.mw_ctid{t}",
            known[*index].0
        );
        if t + 1 == count {
            sql.push_str(&format!(" {one}"));
        } else {
            sql.push_str(&format!(", mw_update{t} AS ({one})"));
        }
    }
    Some(Ok(sql))
}

/// Multi-table and limited `DELETE`s, also by `ctid`.
pub fn render_delete(delete: &Delete) -> Option<Result<String, MiddlewareError>> {
    let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = &delete.from;
    // DELETE a, b FROM a JOIN b ...  /  DELETE FROM a, b USING a JOIN b ...
    let (targets, sources): (Vec<String>, &Vec<TableWithJoins>) = match (&delete.using, delete.tables.is_empty()) {
        (Some(using), _) => (from.iter().map(|t| t.relation.to_string()).collect(), using),
        (None, false) => (delete.tables.iter().map(ToString::to_string).collect(), from),
        (None, true) => {
            if delete.limit.is_none() && delete.order_by.is_empty() {
                return None;
            }
            (from.iter().filter_map(|t| relation_and_alias(&t.relation)).map(|(_, alias)| alias).collect(), from)
        }
    };
    let known = every_table(sources);
    let mut resolved = Vec::new();
    for target in &targets {
        let wanted = bare(target.trim_end_matches(".*"));
        match known.iter().find(|(_, alias)| bare(alias).eq_ignore_ascii_case(&wanted)).or_else(|| known.iter().find(|(name, _)| bare(name).eq_ignore_ascii_case(&wanted))) {
            Some(found) => resolved.push(found.clone()),
            None => return Some(Err(MiddlewareError::Translation(format!("[42P01] unknown table `{target}` in multi-table DELETE")))),
        }
    }
    let source_sql = sources.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
    let tail = render_tail(&delete.selection, &delete.order_by, &delete.limit);
    if let [(relation, alias)] = resolved.as_slice() {
        return Some(Ok(format!("DELETE FROM {relation} WHERE ctid IN (SELECT {alias}.ctid FROM {source_sql}{tail})")));
    }
    let columns = resolved.iter().enumerate().map(|(i, (_, alias))| format!("{alias}.ctid AS mw_ctid{i}")).collect::<Vec<_>>().join(", ");
    let mut sql = format!("WITH mw_rows AS MATERIALIZED (SELECT {columns} FROM {source_sql}{tail})");
    for (i, (relation, _)) in resolved.iter().enumerate() {
        let one = format!("DELETE FROM {relation} WHERE ctid IN (SELECT mw_ctid{i} FROM mw_rows)");
        if i + 1 == resolved.len() {
            sql.push_str(&format!(" {one}"));
        } else {
            sql.push_str(&format!(", mw_delete{i} AS ({one})"));
        }
    }
    Some(Ok(sql))
}

/// Normalises MySQL's INSERT variants to a plain INSERT with an ON CONFLICT clause.
/// Returns the statement text up to the conflict clause, and that clause.
pub fn prepare_insert(insert: &mut Insert) -> Result<String, MiddlewareError> {
    let table = match &insert.table {
        TableObject::TableName(name) => name.clone(),
        other => return Err(MiddlewareError::Translation(format!("INSERT into `{other}` is not supported"))),
    };
    let table_name = table.0.last().map(ToString::to_string).unwrap_or_default();

    // INSERT ... SET a = 1, b = 2
    if !insert.assignments.is_empty() {
        let assignments = std::mem::take(&mut insert.assignments);
        let mut values = Vec::new();
        for Assignment { target, value } in assignments {
            if let AssignmentTarget::ColumnName(name) = target {
                if let Some(ident) = name.0.last().and_then(|p| p.as_ident()) {
                    insert.columns.push(ident.clone());
                    values.push(value.to_string());
                }
            }
        }
        insert.source = Some(Box::new(parse_query(&format!("VALUES ({})", values.iter().map(|v| v.replace('`', "\"")).collect::<Vec<_>>().join(", ")))?));
    }

    // INSERT INTO t () VALUES ()
    let empty_row = matches!(insert.source.as_deref().map(|q| q.body.as_ref()), Some(SetExpr::Values(v)) if v.rows.iter().all(Vec::is_empty));
    if empty_row && insert.columns.is_empty() {
        insert.source = None;
    }

    let replacing = std::mem::replace(&mut insert.replace_into, false);
    let row_alias = insert.insert_alias.take();
    let clause = match insert.on.take() {
        _ if replacing => {
            insert.ignore = false;
            let columns = if insert.columns.is_empty() {
                vec![format!("\"{ALL_COLUMNS_MARKER}\"")]
            } else {
                insert.columns.iter().map(quoted).collect()
            };
            format!(
                " ON CONFLICT ({}) DO UPDATE SET {}",
                columns[0],
                columns.iter().map(|c| format!("{c} = excluded.{c}")).collect::<Vec<_>>().join(", ")
            )
        }
        Some(OnInsert::DuplicateKeyUpdate(assignments)) => {
            // IGNORE only downgrades errors the ON DUPLICATE clause does not handle.
            insert.ignore = false;
            let alias = row_alias.map(|a| bare(&a.row_alias.to_string()));
            let mut assigned = Vec::new();
            let mut sets = Vec::new();
            for Assignment { target, mut value } in assignments {
                let AssignmentTarget::ColumnName(name) = target else { continue };
                let Some(column) = name.0.last().and_then(|p| p.as_ident()) else { continue };
                qualify_update_value(&mut value, &table_name, alias.as_deref());
                // `id = LAST_INSERT_ID(id)` reports the existing row's key, which
                // RETURNING does here for whichever row was written.
                if let Expr::Function(function) = &value {
                    if is_named(function, "LAST_INSERT_ID") {
                        if let FunctionArguments::List(list) = &function.args {
                            if let [FunctionArg::Unnamed(FunctionArgExpr::Expr(inner))] = list.args.as_slice() {
                                value = inner.clone();
                            }
                        }
                    }
                }
                assigned.push(column.value.clone());
                sets.push(format!("{} = {value}", quoted(column)));
            }
            // Which key a duplicate violates is a property of the schema. This is a
            // first guess; the executor corrects it from the catalog.
            let target = insert
                .columns
                .iter()
                .find(|c| !assigned.iter().any(|a| a.eq_ignore_ascii_case(&c.value)))
                .or_else(|| insert.columns.first())
                .map(quoted)
                .unwrap_or_else(|| format!("\"{ALL_COLUMNS_MARKER}\""));
            format!(" ON CONFLICT ({target}) DO UPDATE SET {}", sets.join(", "))
        }
        Some(OnInsert::OnConflict(conflict)) => format!(" {conflict}"),
        _ if insert.ignore => {
            insert.ignore = false;
            " ON CONFLICT DO NOTHING".to_string()
        }
        _ => String::new(),
    };
    if insert.source.is_none() && insert.columns.is_empty() {
        // DEFAULT VALUES, which the parser prints itself.
        return Ok(clause);
    }
    Ok(clause)
}

fn quoted(ident: &Ident) -> String {
    format!("\"{}\"", ident.value.replace('"', "\"\""))
}

fn parse_query(sql: &str) -> Result<Query, MiddlewareError> {
    match parse_postgres_sql(sql)?.into_iter().next() {
        Some(Statement::Query(query)) => Ok(*query),
        _ => Err(MiddlewareError::Translation("could not normalise INSERT source".into())),
    }
}

/// In `ON DUPLICATE KEY UPDATE`, a bare column is the existing row's and `VALUES(c)`
/// (or a row alias) is the rejected one's. PostgreSQL calls the bare name ambiguous.
fn qualify_update_value(value: &mut Expr, table: &str, row_alias: Option<&str>) {
    struct Qualify<'a> {
        table: &'a str,
        row_alias: Option<&'a str>,
    }
    impl VisitorMut for Qualify<'_> {
        type Break = ();
        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(f) if is_named(f, "VALUES") || is_named(f, "VALUE") => {
                    if let FunctionArguments::List(list) = &f.args {
                        if let [FunctionArg::Unnamed(FunctionArgExpr::Expr(arg))] = list.args.as_slice() {
                            // The argument was qualified on the way up; keep its last part.
                            let column = match arg {
                                Expr::Identifier(ident) => Some(ident.clone()),
                                Expr::CompoundIdentifier(parts) => parts.last().cloned(),
                                _ => None,
                            };
                            if let Some(column) = column {
                                *expr = Expr::CompoundIdentifier(vec![Ident::new("excluded"), column]);
                            }
                        }
                    }
                }
                Expr::Identifier(ident) if !ident.value.contains(['(', ' ']) => {
                    *expr = Expr::CompoundIdentifier(vec![Ident::new(self.table), ident.clone()]);
                }
                Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                    if self.row_alias.is_some_and(|alias| parts[0].value.eq_ignore_ascii_case(alias)) {
                        parts[0] = Ident::new("excluded");
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let _: ControlFlow<()> = VisitMut::visit(value, &mut Qualify { table, row_alias });
}
