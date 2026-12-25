//! MySQL spellings the parser does not know, rewritten to ones it does.
//!
//! This works on tokens, before parsing, so strings, comments and quoted identifiers
//! are never touched. Every rule is a respelling: what a statement *means* in
//! PostgreSQL is decided later, in `semantics` and `ddl`.

use crate::session::skip_opaque;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Word,
    /// A number, string or quoted identifier.
    Operand,
    Symbol(u8),
}

#[derive(Clone, Copy, Debug)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
    /// Parentheses this token is inside of.
    depth: usize,
}

struct Rewriter<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
    edits: Vec<(usize, usize, String)>,
}

/// The rewritten statement, and whether it was a view declared WITH CHECK OPTION.
pub struct Normalized {
    pub sql: String,
    pub check_option: Option<String>,
}

fn tokenize(sql: &str) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let (mut tokens, mut i, mut depth) = (Vec::new(), 0, 0usize);
    while i < bytes.len() {
        if let Some(end) = skip_opaque(sql, i) {
            if matches!(bytes[i], b'\'' | b'"' | b'`') {
                tokens.push(Token { kind: Kind::Operand, start: i, end, depth });
            }
            i = end;
            continue;
        }
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$' || bytes[i] >= 0x80) {
                i += 1;
            }
            let kind = if sql[start..i].bytes().all(|b| b.is_ascii_digit()) { Kind::Operand } else { Kind::Word };
            tokens.push(Token { kind, start, end: i, depth });
        } else {
            if c == b')' {
                depth = depth.saturating_sub(1);
            }
            tokens.push(Token { kind: Kind::Symbol(c), start: i, end: i + 1, depth });
            if c == b'(' {
                depth += 1;
            }
            i += 1;
        }
    }
    tokens
}

/// Words after which an expression begins, so that `MOD (` there is a function call.
const BEFORE_EXPRESSION: &[&str] = &[
    "SELECT", "DISTINCT", "ALL", "WHERE", "AND", "OR", "XOR", "NOT", "ON", "HAVING", "BY", "WHEN", "THEN", "ELSE", "CASE", "IN", "LIKE", "BETWEEN",
    "SET", "VALUES", "VALUE", "LIMIT", "IS", "DIV", "MOD", "REGEXP", "RLIKE", "INTERVAL", "RETURNING", "DEFAULT", "BINARY", "AS",
];

const COMPOUND_UNITS: &[&str] = &[
    "SECOND_MICROSECOND", "MINUTE_MICROSECOND", "MINUTE_SECOND", "HOUR_MICROSECOND", "HOUR_SECOND", "HOUR_MINUTE", "DAY_MICROSECOND", "DAY_SECOND",
    "DAY_MINUTE", "DAY_HOUR", "YEAR_MONTH",
];

impl<'a> Rewriter<'a> {
    fn text(&self, i: usize) -> &'a str {
        self.tokens.get(i).map_or("", |t| &self.sql[t.start..t.end])
    }

    fn is(&self, i: usize, word: &str) -> bool {
        self.tokens.get(i).is_some_and(|t| t.kind == Kind::Word) && self.text(i).eq_ignore_ascii_case(word)
    }

    fn is_any(&self, i: usize, words: &[&str]) -> bool {
        words.iter().any(|w| self.is(i, w))
    }

    fn symbol(&self, i: usize, symbol: u8) -> bool {
        self.tokens.get(i).is_some_and(|t| t.kind == Kind::Symbol(symbol))
    }

    fn replace(&mut self, first: usize, last: usize, with: &str) {
        self.edits.push((self.tokens[first].start, self.tokens[last].end, with.to_string()));
    }

    fn insert(&mut self, before: usize, text: &str) {
        let at = self.tokens[before].start;
        self.edits.push((at, at, text.to_string()));
    }

    /// The index after the parenthesis closing the one at `open`.
    fn after_group(&self, open: usize) -> usize {
        let depth = self.tokens[open].depth;
        (open + 1..self.tokens.len()).find(|&i| self.symbol(i, b')') && self.tokens[i].depth == depth).map_or(self.tokens.len(), |i| i + 1)
    }

    /// The end of the comma separated item starting at `from`.
    fn item_end(&self, from: usize, depth: usize) -> usize {
        (from..self.tokens.len())
            .find(|&i| self.tokens[i].depth < depth || (self.tokens[i].depth == depth && (self.symbol(i, b',') || self.symbol(i, b';'))))
            .unwrap_or(self.tokens.len())
    }

    /// `[db.]name`, returning the index after it.
    fn after_name(&self, mut i: usize) -> usize {
        i += 1;
        while self.symbol(i, b'.') {
            i += 2;
        }
        i
    }

    /// `CAST(... AS BINARY)` around the operand at `from`, in place of the operator at
    /// `operator` if there is one.
    fn binary_operand(&mut self, from: usize, operator: Option<usize>) {
        let end = match self.tokens[from].kind {
            Kind::Symbol(b'(') => self.after_group(from),
            Kind::Symbol(b'?') | Kind::Operand => self.after_name(from),
            Kind::Symbol(_) => return,
            Kind::Word => {
                let end = self.after_name(from);
                if self.symbol(end, b'(') { self.after_group(end) } else { end }
            }
        };
        match operator {
            Some(operator) => self.replace(operator, operator, "CAST("),
            None => self.insert(from, "CAST("),
        }
        let at = self.tokens.get(end).map_or(self.sql.trim_end().len(), |t| t.start);
        self.edits.push((at, at, " AS BINARY) ".to_string()));
    }

    fn finish(mut self) -> String {
        if self.edits.is_empty() {
            return self.sql.to_string();
        }
        self.edits.sort_by_key(|(start, end, _)| (*start, *end));
        let (mut out, mut at) = (String::with_capacity(self.sql.len() + 32), 0);
        for (start, end, with) in &self.edits {
            if *start < at {
                continue;
            }
            out.push_str(&self.sql[at..*start]);
            out.push_str(with);
            at = *end;
        }
        out.push_str(&self.sql[at..]);
        out
    }

    /// The type and attributes of one column, `from` being its data type.
    fn column_definition(&mut self, from: usize, end: usize) {
        let depth = match self.tokens.get(from) {
            Some(token) => token.depth,
            None => return,
        };
        if self.is(from, "SERIAL") {
            self.replace(from, from, "BIGINT UNSIGNED NOT NULL AUTO_INCREMENT UNIQUE");
            return;
        }
        if self.is(from, "NATIONAL") {
            self.replace(from, from, "");
        } else if self.is(from, "NCHAR") {
            self.replace(from, from, "CHAR");
        } else if self.is(from, "LONG") {
            let varchar = self.is_any(from + 1, &["VARCHAR", "VARBINARY"]);
            let name = if self.is(from + 1, "VARBINARY") { "MEDIUMBLOB" } else { "MEDIUMTEXT" };
            self.replace(from, if varchar { from + 1 } else { from }, name);
        }
        let zerofill = (from..end).find(|&i| self.tokens[i].depth == depth && self.is(i, "ZEROFILL"));
        if let Some(zerofill) = zerofill {
            // ZEROFILL implies UNSIGNED.
            let unsigned = (from..end).any(|i| self.is(i, "UNSIGNED"));
            self.replace(zerofill, zerofill, if unsigned { "" } else { "UNSIGNED" });
        }
        for i in from + 1..end {
            if self.tokens[i].depth != depth {
                continue;
            }
            if self.is(i, "SIGNED") || ((self.is(i, "BINARY") || self.is(i, "ASCII") || self.is(i, "UNICODE")) && !self.is_any(i - 1, &["SET", "CHARSET", "COLLATE", "DEFAULT"]) && !self.symbol(i - 1, b'=')) {
                self.replace(i, i, "");
            } else if self.is(i, "CHARSET") {
                self.replace(i, i, "CHARACTER SET");
            } else if self.is(i, "KEY") && !self.is_any(i - 1, &["PRIMARY", "UNIQUE"]) {
                self.replace(i, i, "PRIMARY KEY");
            } else if self.is_any(i, &["PERSISTENT"]) {
                self.replace(i, i, "STORED");
            } else if self.is(i, "REFERENCES") {
                break;
            }
        }
    }

    fn create(&mut self) {
        let mut i = 1;
        if self.is(i, "OR") && self.is(i + 1, "REPLACE") {
            i += 2;
        }
        let head = i;
        while i < self.tokens.len() && !self.is_any(i, &["VIEW", "TABLE", "INDEX", "DATABASE", "SCHEMA", "SELECT"]) && !self.symbol(i, b'(') {
            i += 1;
        }
        if self.is(i, "VIEW") {
            // ALGORITHM, DEFINER and SQL SECURITY.
            if i > head {
                self.replace(head, i - 1, "");
            }
        } else if self.is(i, "TABLE") {
            self.create_table(i + 1);
        }
    }

    fn create_table(&mut self, mut i: usize) {
        if self.is(i, "IF") {
            i += 3;
        }
        i = self.after_name(i);
        if self.symbol(i, b'(') {
            if self.is(i + 1, "SELECT") || (self.symbol(i + 1, b'(') && self.is(i + 2, "SELECT")) {
                self.insert(i, "AS ");
                return;
            }
            let close = self.after_group(i);
            let mut item = i + 1;
            while item < close {
                let end = self.item_end(item, self.tokens[item].depth).min(close.saturating_sub(1).max(item));
                let constraint = self.is_any(item, &["KEY", "INDEX", "PRIMARY", "UNIQUE", "FOREIGN", "CONSTRAINT", "FULLTEXT", "SPATIAL", "CHECK", "LIKE"]);
                if !constraint && item + 1 < end {
                    self.column_definition(item + 1, end);
                }
                item = end + 1;
            }
            i = close;
        }
        // How the storage is partitioned does not change what a table holds.
        let partition = (i..self.tokens.len()).find(|&p| self.tokens[p].depth == 0 && self.is(p, "PARTITION") && self.is(p + 1, "BY"));
        if let Some(partition) = partition {
            let select = (partition..self.tokens.len()).find(|&p| self.tokens[p].depth == 0 && self.is_any(p, &["AS", "SELECT"]));
            self.replace(partition, select.unwrap_or(self.tokens.len()) - 1, "");
        }
    }

    fn alter_table(&mut self) {
        let mut i = 1;
        while self.is_any(i, &["ONLINE", "IGNORE"]) {
            self.replace(i, i, "");
            i += 1;
        }
        if !self.is(i, "TABLE") {
            return;
        }
        i += 1;
        if self.is(i, "IF") {
            i += 2;
        }
        i = self.after_name(i);
        while i < self.tokens.len() {
            let end = self.item_end(i, 0);
            if self.is(i, "ADD") {
                let mut at = i + 1;
                let explicit = self.is(at, "COLUMN");
                if explicit {
                    at += 1;
                }
                if self.is(at, "IF") {
                    at += 3;
                }
                let constraint = !explicit && self.is_any(at, &["KEY", "INDEX", "PRIMARY", "UNIQUE", "FOREIGN", "CONSTRAINT", "FULLTEXT", "SPATIAL", "CHECK", "PARTITION"]);
                if self.symbol(at, b'(') {
                    // ADD (a INT, b INT)
                    let close = self.after_group(at) - 1;
                    self.replace(at, at, if explicit { "" } else { "COLUMN " });
                    let mut item = at + 1;
                    while item < close {
                        let item_end = self.item_end(item, 1).min(close);
                        self.column_definition(item + 1, item_end);
                        if self.symbol(item_end, b',') {
                            self.replace(item_end, item_end, ", ADD COLUMN");
                        }
                        item = item_end + 1;
                    }
                    if close < self.tokens.len() {
                        self.replace(close, close, "");
                    }
                } else if !constraint {
                    self.column_definition(at + 1, end);
                }
            } else if self.is_any(i, &["MODIFY", "CHANGE"]) {
                let at = if self.is(i + 1, "COLUMN") { i + 2 } else { i + 1 };
                self.column_definition(at + if self.is(i, "CHANGE") { 2 } else { 1 }, end);
            } else if self.is(i, "DROP") && self.is(i + 1, "KEY") {
                self.replace(i + 1, i + 1, "INDEX");
            } else if self.is(i, "RENAME") && !self.is_any(i + 1, &["TO", "COLUMN", "INDEX", "KEY"]) {
                let to = if self.is_any(i + 1, &["AS"]) || self.symbol(i + 1, b'=') { i + 1 } else { i };
                self.replace(i, to, "RENAME TO");
            }
            i = end + 1;
        }
    }

    fn update(&mut self) {
        let mut i = 1;
        while self.is_any(i, &["LOW_PRIORITY", "IGNORE"]) {
            self.replace(i, i, "");
            i += 1;
        }
        while i < self.tokens.len() && !(self.tokens[i].depth == 0 && self.is(i, "SET")) {
            if self.tokens[i].depth == 0 && self.symbol(i, b',') {
                self.replace(i, i, " CROSS JOIN ");
            }
            i += 1;
        }
    }

    fn expressions(&mut self) {
        for i in 0..self.tokens.len() {
            if self.tokens[i].kind == Kind::Symbol(b'{') && self.is_any(i + 1, &["d", "t", "ts"]) && self.symbol(i + 3, b'}') {
                // ODBC literals: {d '2001-01-01'}
                let name = if self.is(i + 1, "d") { "DATE" } else if self.is(i + 1, "t") { "TIME" } else { "TIMESTAMP" };
                self.replace(i, i + 1, name);
                self.replace(i + 3, i + 3, "");
            }
            if self.tokens[i].kind != Kind::Word || i == 0 {
                continue;
            }
            if self.is_any(i, &["JOIN", "FROM"]) && self.symbol(i + 1, b'(') {
                // JOIN (a, b) ON ...
                let (depth, close) = (self.tokens[i].depth + 1, self.after_group(i + 1));
                if !self.is_any(i + 2, &["SELECT", "WITH", "VALUES"]) && !self.symbol(i + 2, b'(') {
                    let inside = close.saturating_sub(1);
                    let is_list = (i + 2..inside).any(|t| self.symbol(t, b',') || self.is(t, "JOIN") || self.is(t, "STRAIGHT_JOIN") || self.symbol(t, b'('));
                    if !is_list && self.is(i, "JOIN") && inside > i + 2 && inside < self.tokens.len() {
                        // JOIN (t) ON ...
                        self.replace(i + 1, i + 1, "");
                        self.replace(inside, inside, "");
                    }
                    for comma in i + 2..close {
                        if self.tokens[comma].depth == depth && self.symbol(comma, b',') {
                            self.replace(comma, comma, " CROSS JOIN ");
                        }
                    }
                }
            }
            if self.is(i, "COLLATE") && !self.symbol(i - 1, b'.') && i + 1 < self.tokens.len() && !self.symbol(i + 1, b',') {
                // PostgreSQL has none of MySQL's collations. What is left of a binary one
                // is that LIKE minds the case.
                let name = self.tokens[i + 1].start;
                let binary = self.sql[name..].split(|c: char| !(c.is_alphanumeric() || c == '_')).next().is_some_and(|n| n.to_ascii_lowercase().ends_with("_bin"));
                self.replace(i, i + 1, "");
                let like = [i.wrapping_sub(2), i + 2, i + 3].into_iter().find(|&at| self.is(at, "LIKE"));
                if let (true, Some(like)) = (binary, like) {
                    if like + 1 < self.tokens.len() && like + 1 != i && !self.is(like + 1, "BINARY") {
                        self.binary_operand(like + 1, None);
                    }
                }
            } else if self.is(i, "BINARY") && !self.is_any(0, &["CREATE", "ALTER"]) && !self.is(i - 1, "AS") && !(self.is(i - 1, "SET") && self.is(i - 2, "CHARACTER")) {
                // It binds more tightly than the parser thinks: BINARY a = b is
                // (BINARY a) = b.
                let begins = match self.tokens[i - 1].kind {
                    Kind::Operand => false,
                    Kind::Symbol(b) => b != b')',
                    Kind::Word => self.is_any(i - 1, BEFORE_EXPRESSION),
                };
                if begins && i + 1 < self.tokens.len() {
                    self.binary_operand(i + 1, Some(i));
                }
            } else if self.is(i, "MOD") {
                let operand = match self.tokens[i - 1].kind {
                    Kind::Operand => true,
                    Kind::Symbol(b) => b == b')',
                    Kind::Word => !self.is_any(i - 1, BEFORE_EXPRESSION),
                };
                if operand {
                    self.replace(i, i, "%");
                }
            } else if self.is(i, "INTERVAL") && !self.symbol(i - 1, b'.') {
                let depth = self.tokens[i].depth;
                let unit = (i + 2..self.tokens.len())
                    .take_while(|&u| self.tokens[u].depth >= depth && !(self.tokens[u].depth == depth && self.symbol(u, b',')))
                    .find(|&u| self.tokens[u].depth == depth && self.is_any(u, COMPOUND_UNITS));
                if let Some(unit) = unit {
                    let name = self.text(unit).to_ascii_uppercase();
                    self.insert(i + 1, "mw_compound_interval(");
                    let to = if name == "YEAR_MONTH" { "MONTH" } else { "MICROSECOND" };
                    self.replace(unit, unit, &format!(", '{name}') {to}"));
                }
            }
        }
    }
}

pub fn normalize(sql: &str) -> Normalized {
    let mut rewriter = Rewriter { sql, tokens: tokenize(sql), edits: Vec::new() };
    let r = &mut rewriter;
    let mut check_option = None;
    if r.is(0, "CREATE") {
        let n = r.tokens.len();
        let n = if n > 0 && r.symbol(n - 1, b';') { n - 1 } else { n };
        if n > 4 && r.is(n - 1, "OPTION") && r.is(n - 2, "CHECK") {
            let scoped = r.is_any(n - 3, &["CASCADED", "LOCAL"]);
            let with = if scoped { n - 4 } else { n - 3 };
            if r.is(with, "WITH") {
                check_option = Some(r.sql[r.tokens[with].start..r.tokens[n - 1].end].to_string());
                r.replace(with, n - 1, "");
            }
        }
        r.create();
    } else if r.is(0, "ALTER") && r.is_any(1, &["VIEW", "ALGORITHM", "DEFINER", "SQL"]) {
        if let Some(view) = (1..r.tokens.len()).find(|&i| r.is(i, "VIEW")) {
            r.replace(0, view, "CREATE OR REPLACE VIEW");
        }
    } else if r.is(0, "ALTER") {
        r.alter_table();
    } else if r.is_any(0, &["DROP", "RENAME"]) {
        let at = if r.is(1, "TEMPORARY") { 2 } else { 1 };
        if r.is(at, "TABLES") {
            r.replace(at, at, "TABLE");
        }
        if r.is(0, "RENAME") && r.is(at + 1, "IF") {
            r.replace(at + 1, at + 2, "");
        }
    } else {
        if r.is_any(0, &["INSERT", "REPLACE"]) {
            // INTO is optional, and VALUE a synonym.
            let mut at = 1;
            while r.is_any(at, &["LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY", "IGNORE"]) {
                at += 1;
            }
            if !r.is(at, "INTO") && at < r.tokens.len() {
                r.insert(at, "INTO ");
            } else {
                at += 1;
            }
            let mut next = r.after_name(at);
            if r.symbol(next, b'(') {
                next = r.after_group(next);
            }
            if r.is(next, "VALUE") {
                r.replace(next, next, "VALUES");
            }
        } else if r.is(0, "SHOW") && r.is(1, "LOCAL") {
            r.replace(1, 1, "SESSION");
        } else if r.is(0, "DELETE") {
            // DELETE t1.*, t2.* FROM ...
            for i in 1..r.tokens.len() {
                if r.is(i, "WHERE") {
                    break;
                }
                if r.symbol(i, b'.') && r.symbol(i + 1, b'*') {
                    r.replace(i, i + 1, "");
                }
            }
        }
        if r.is(0, "UPDATE") {
            r.update();
        }
        r.expressions();
    }
    if (r.is(0, "CREATE") || r.is(0, "ALTER")) && r.tokens.iter().any(|t| t.kind == Kind::Word && r.sql[t.start..t.end].eq_ignore_ascii_case("SELECT")) {
        r.expressions();
    }
    Normalized { sql: rewriter.finish(), check_option }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn squeezed(sql: &str) -> String {
        normalize(sql).sql.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn respells_column_attributes() {
        assert_eq!(
            squeezed("CREATE TABLE t (a INT KEY, b INT(6) UNSIGNED ZEROFILL DEFAULT '0 ZEROFILL', c INT ZEROFILL, d CHAR(3) BINARY, e VARCHAR(9) CHARSET latin1, KEY (b))"),
            "CREATE TABLE t (a INT PRIMARY KEY, b INT(6) UNSIGNED DEFAULT '0 ZEROFILL', c INT UNSIGNED, d CHAR(3) , e VARCHAR(9) CHARACTER SET latin1, KEY (b))"
        );
        assert_eq!(squeezed("CREATE TABLE t (a INT UNIQUE KEY, b BINARY(3))"), "CREATE TABLE t (a INT UNIQUE KEY, b BINARY(3))");
        assert_eq!(squeezed("CREATE TABLE t (id SERIAL, b INT)"), "CREATE TABLE t (id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT UNIQUE, b INT)");
    }

    #[test]
    fn respells_alter_table_operations() {
        assert_eq!(squeezed("ALTER TABLE t ADD (a INT, b INT ZEROFILL), DROP KEY k"), "ALTER TABLE t ADD COLUMN a INT, ADD COLUMN b INT UNSIGNED, DROP INDEX k");
        assert_eq!(squeezed("ALTER TABLE t RENAME u"), "ALTER TABLE t RENAME TO u");
        assert_eq!(squeezed("ALTER TABLE `t` ADD KEY `k` (`a`)"), "ALTER TABLE `t` ADD KEY `k` (`a`)");
    }

    #[test]
    fn respells_expressions_only_where_they_are_expressions() {
        assert_eq!(squeezed("SELECT a MOD 3, MOD(a, 3), 'a MOD b'"), "SELECT a % 3, MOD(a, 3), 'a MOD b'");
        assert_eq!(squeezed("SELECT a FROM t WHERE a COLLATE utf8_bin = 'x'"), "SELECT a FROM t WHERE a = 'x'");
        assert_eq!(squeezed("SELECT d + INTERVAL '1:1' HOUR_MINUTE"), "SELECT d + INTERVAL mw_compound_interval('1:1' , 'HOUR_MINUTE') MICROSECOND");
    }

    #[test]
    fn leaves_ordinary_statements_exactly_as_they_are() {
        for sql in ["SELECT 'é', `key` FROM `t` WHERE a = 1 -- MOD", "INSERT INTO t (`mod`) VALUES (1)", "UPDATE t SET a = 1, b = 2", "CREATE TABLE `t` (`a` int NOT NULL, PRIMARY KEY (`a`)) ENGINE=InnoDB"] {
            assert_eq!(normalize(sql).sql, sql);
        }
    }

    #[test]
    fn views_and_multi_table_updates() {
        let view = normalize("CREATE ALGORITHM=MERGE DEFINER=`a`@`b` SQL SECURITY INVOKER VIEW v AS SELECT 1 WITH CHECK OPTION");
        assert_eq!(view.sql.split_whitespace().collect::<Vec<_>>().join(" "), "CREATE VIEW v AS SELECT 1");
        assert_eq!(view.check_option.as_deref(), Some("WITH CHECK OPTION"));
        assert_eq!(squeezed("UPDATE a, b SET a.x = b.x, a.y = 1"), "UPDATE a CROSS JOIN b SET a.x = b.x, a.y = 1");
    }

    #[test]
    fn binary_applies_to_one_operand() {
        assert_eq!(squeezed("SELECT 1 FROM t WHERE BINARY t.a = 'x' AND b"), "SELECT 1 FROM t WHERE CAST( t.a AS BINARY) = 'x' AND b");
        assert_eq!(squeezed("SELECT CAST(a AS BINARY)"), "SELECT CAST(a AS BINARY)");
        assert_eq!(squeezed("SELECT a COLLATE utf8mb4_bin LIKE 'x'"), "SELECT a LIKE CAST('x' AS BINARY)");
        assert_eq!(squeezed("SELECT a LIKE 'x' COLLATE utf8_bin"), "SELECT a LIKE CAST('x' AS BINARY)");
    }
}
