//! SQL text helpers: statement splitting/classification, identifier quoting, formatting,
//! keyword lists for autocomplete. SHARED CONTRACT (signatures).
use crate::model::{Driver, StatementRange};
use crate::sqltok;

/// Splits `sql` into statements (respects quotes, comments, dollar quoting, MySQL DELIMITER-free
/// code) and classifies each one. Empty statements are skipped. Offsets are byte offsets.
pub fn split_statements(driver: Driver, sql: &str) -> Vec<StatementRange> {
    sqltok::split(driver, sql)
        .into_iter()
        .map(|r| {
            let info = sqltok::inspect(driver, &r.tokens);
            let kind = if info.class.main.is_empty() { info.class.first.clone() } else { info.class.main.clone() };
            StatementRange {
                start: r.start,
                end: r.end,
                sql: sql[r.start..r.end].to_string(),
                kind,
                writes: info.writes,
                table: info.table,
                no_where: info.no_where,
                target_schema: info.target_schema,
                target_table: info.target_table,
            }
        })
        .collect()
}

/// Whether every statement of `sql` only reads (what a read-only connection allows: SELECT,
/// SHOW, DESCRIBE, EXPLAIN without ANALYZE, PRAGMA reads; no writes, locking reads, SET, CALL or
/// transaction control). Only such SQL may run without the user running it right now (tab
/// restore and the like). Stricter than `!StatementRange::writes`.
pub fn reads_only(driver: Driver, sql: &str) -> bool {
    sqltok::script_reads_only(driver, sql)
}

/// The statement containing byte offset `cursor` (or the nearest one before it).
pub fn statement_at(driver: Driver, sql: &str, cursor: usize) -> Option<StatementRange> {
    let all = split_statements(driver, sql);
    let mut best: Option<StatementRange> = None;
    for s in &all {
        if s.start <= cursor {
            best = Some(s.clone());
        }
        // the cursor sits inside, or right after the statement (before its ';')
        if cursor >= s.start && cursor <= s.end {
            return Some(s.clone());
        }
    }
    best.or_else(|| all.into_iter().next())
}

/// Quotes an identifier for the dialect (`name`, "name").
pub fn quote_ident(driver: Driver, ident: &str) -> String {
    match driver {
        Driver::Mysql => format!("`{}`", ident.replace('`', "``")),
        _ => format!("\"{}\"", ident.replace('"', "\"\"")),
    }
}

/// A string literal for the dialect (`'it''s'`; MySQL also doubles backslashes).
pub fn quote_literal(driver: Driver, s: &str) -> String {
    crate::query::quote_string(driver, s)
}

/// A LIKE pattern literal plus its ESCAPE clause: `prefix` + `term` (with `\`, `%` and `_`
/// escaped) + `suffix`, e.g. `'%50\%%' ESCAPE '\'` for a contains search on `50%`.
pub fn like_literal(driver: Driver, prefix: &str, term: &str, suffix: &str) -> String {
    let pat = format!("{prefix}{}{suffix}", crate::query::like_escape(term));
    format!("{}{}", quote_literal(driver, &pat), crate::query::esc_clause(driver))
}

/// The condition "find in database" matches `column` with (`mode`: "contains" | "exact" |
/// "starts_with"), with the term inlined as a literal; for opening a hit as a table filter.
pub fn find_filter(driver: Driver, column: &str, mode: &str, term: &str, case_sensitive: bool) -> String {
    crate::query::find_filter(driver, column, mode, term, case_sensitive)
}

/// Pretty-prints SQL (console "Format").
pub fn format_sql(sql: &str) -> String {
    let opts = sqlformat::FormatOptions {
        indent: sqlformat::Indent::Spaces(2),
        uppercase: Some(true),
        lines_between_queries: 2,
        ignore_case_convert: None,
    };
    sqlformat::format(sql, &sqlformat::QueryParams::None, &opts)
}

const PG_KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "NULL", "IS", "IN", "LIKE", "ILIKE", "BETWEEN", "EXISTS", "AS",
    "ON", "JOIN", "INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "CROSS JOIN", "LATERAL", "GROUP BY",
    "ORDER BY", "HAVING", "LIMIT", "OFFSET", "DISTINCT", "DISTINCT ON", "UNION", "UNION ALL", "INTERSECT", "EXCEPT",
    "CASE", "WHEN", "THEN", "ELSE", "END", "ASC", "DESC", "NULLS FIRST", "NULLS LAST", "INSERT INTO", "VALUES",
    "RETURNING", "ON CONFLICT", "DO NOTHING", "DO UPDATE", "UPDATE", "SET", "DELETE FROM", "USING",
    "CREATE TABLE", "CREATE INDEX", "CREATE VIEW", "CREATE MATERIALIZED VIEW", "ALTER TABLE", "DROP TABLE",
    "DROP INDEX", "TRUNCATE", "PRIMARY KEY", "FOREIGN KEY", "REFERENCES", "DEFAULT", "UNIQUE", "CHECK",
    "CONSTRAINT", "WITH", "RECURSIVE", "EXPLAIN", "ANALYZE", "VACUUM", "BEGIN", "COMMIT", "ROLLBACK", "TRUE",
    "FALSE", "COUNT", "SUM", "AVG", "MIN", "MAX", "COALESCE", "NULLIF", "GREATEST", "LEAST", "CAST", "LOWER",
    "UPPER", "LENGTH", "SUBSTRING", "TRIM", "REPLACE", "CONCAT", "STRING_AGG", "ARRAY_AGG", "JSON_AGG",
    "JSONB_AGG", "JSONB_BUILD_OBJECT", "TO_CHAR", "TO_DATE", "DATE_TRUNC", "EXTRACT", "AGE", "NOW",
    "CURRENT_DATE", "CURRENT_TIMESTAMP", "INTERVAL", "GENERATE_SERIES", "UNNEST", "OVER", "PARTITION BY",
    "ROW_NUMBER", "RANK", "DENSE_RANK", "LAG", "LEAD", "FILTER", "SHOW", "SET search_path TO",
];

const MYSQL_KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "NULL", "IS", "IN", "LIKE", "REGEXP", "BETWEEN", "EXISTS", "AS",
    "ON", "JOIN", "INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "CROSS JOIN", "STRAIGHT_JOIN", "GROUP BY", "ORDER BY",
    "HAVING", "LIMIT", "OFFSET", "DISTINCT", "UNION", "UNION ALL", "CASE", "WHEN", "THEN", "ELSE", "END", "ASC",
    "DESC", "INSERT INTO", "INSERT IGNORE INTO", "REPLACE INTO", "VALUES", "ON DUPLICATE KEY UPDATE", "UPDATE",
    "SET", "DELETE FROM", "CREATE TABLE", "CREATE INDEX", "CREATE VIEW", "ALTER TABLE", "DROP TABLE",
    "DROP INDEX", "TRUNCATE", "PRIMARY KEY", "FOREIGN KEY", "REFERENCES", "DEFAULT", "UNIQUE", "AUTO_INCREMENT",
    "ENGINE", "CHARSET", "COLLATE", "WITH", "RECURSIVE", "EXPLAIN", "DESCRIBE", "SHOW TABLES", "SHOW DATABASES",
    "SHOW COLUMNS FROM", "SHOW CREATE TABLE", "SHOW INDEX FROM", "SHOW PROCESSLIST", "SHOW VARIABLES LIKE",
    "SHOW STATUS LIKE", "USE", "BEGIN", "START TRANSACTION", "COMMIT", "ROLLBACK", "TRUE", "FALSE", "COUNT",
    "SUM", "AVG", "MIN", "MAX", "COALESCE", "IFNULL", "IF", "NULLIF", "GREATEST", "LEAST", "CAST", "CONVERT",
    "LOWER", "UPPER", "LENGTH", "CHAR_LENGTH", "SUBSTRING", "SUBSTRING_INDEX", "TRIM", "REPLACE", "CONCAT",
    "CONCAT_WS", "GROUP_CONCAT", "JSON_EXTRACT", "JSON_UNQUOTE", "JSON_OBJECT", "JSON_ARRAYAGG", "DATE_FORMAT",
    "DATE_ADD", "DATE_SUB", "DATEDIFF", "STR_TO_DATE", "UNIX_TIMESTAMP", "FROM_UNIXTIME", "NOW", "CURDATE",
    "CURRENT_DATE", "CURRENT_TIMESTAMP", "INTERVAL", "OVER", "PARTITION BY", "ROW_NUMBER", "RANK",
    "DENSE_RANK", "LAG", "LEAD",
];

const SQLITE_KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "NULL", "IS", "IN", "LIKE", "GLOB", "BETWEEN", "EXISTS", "AS",
    "ON", "JOIN", "INNER JOIN", "LEFT JOIN", "CROSS JOIN", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET",
    "DISTINCT", "UNION", "UNION ALL", "INTERSECT", "EXCEPT", "CASE", "WHEN", "THEN", "ELSE", "END", "ASC", "DESC",
    "INSERT INTO", "INSERT OR REPLACE INTO", "INSERT OR IGNORE INTO", "VALUES", "RETURNING", "ON CONFLICT",
    "DO NOTHING", "UPDATE", "SET", "DELETE FROM", "CREATE TABLE", "CREATE INDEX", "CREATE VIEW", "ALTER TABLE",
    "DROP TABLE", "DROP INDEX", "PRIMARY KEY", "FOREIGN KEY", "REFERENCES", "DEFAULT", "UNIQUE", "CHECK",
    "AUTOINCREMENT", "WITHOUT ROWID", "WITH", "RECURSIVE", "EXPLAIN", "EXPLAIN QUERY PLAN", "PRAGMA", "BEGIN",
    "COMMIT", "ROLLBACK", "VACUUM", "ATTACH", "COUNT", "SUM", "AVG", "MIN", "MAX", "TOTAL", "COALESCE", "IFNULL",
    "IIF", "NULLIF", "CAST", "LOWER", "UPPER", "LENGTH", "SUBSTR", "TRIM", "REPLACE", "INSTR", "PRINTF",
    "GROUP_CONCAT", "JSON_EXTRACT", "JSON_OBJECT", "JSON_GROUP_ARRAY", "DATE", "TIME", "DATETIME", "STRFTIME",
    "JULIANDAY", "TYPEOF", "OVER", "PARTITION BY", "ROW_NUMBER", "RANK", "DENSE_RANK", "LAG", "LEAD",
];

/// SQL keywords and common functions for autocomplete, uppercase.
pub fn keywords(driver: Driver) -> &'static [&'static str] {
    match driver {
        Driver::Postgres => PG_KEYWORDS,
        Driver::Mysql => MYSQL_KEYWORDS,
        Driver::Sqlite => SQLITE_KEYWORDS,
    }
}

const SQL_START: &[&str] = &[
    "select", "with", "insert", "update", "delete", "show", "describe", "desc", "explain", "create", "alter", "drop",
    "set", "use", "begin", "commit", "rollback", "pragma", "truncate", "grant", "revoke", "replace", "call", "values",
    "table", "analyze", "vacuum", "start", "savepoint", "release", "lock", "unlock", "merge", "copy", "do", "kill",
    "flush", "optimize", "repair", "check", "comment", "reindex", "refresh", "cluster", "listen", "notify",
    "prepare", "execute", "deallocate", "discard", "reset", "attach", "detach", "handler", "load", "end", "abort",
];

const PROSE_WORDS: &[&str] = &[
    "me", "my", "i", "please", "what", "which", "how", "many", "much", "who", "whom", "whose", "why", "give", "tell",
    "list", "find", "get", "the", "of", "newest", "oldest", "latest", "last", "top", "most", "least", "this", "these",
    "those", "that", "there", "are", "was", "were", "does", "did", "can", "could", "would", "should", "about",
    "every", "each", "per", "than", "their", "them", "they", "it", "its", "our", "we", "you", "your", "some", "any",
    "show", "want", "need", "made", "make", "biggest", "largest", "smallest", "recent", "today", "yesterday", "week",
    "month", "year", "ago", "since", "before", "after", "during", "who's", "what's",
];

const SQL_WORDS: &[&str] = &[
    "from", "where", "into", "values", "set", "table", "tables", "join", "group", "order", "by", "limit", "as",
    "on", "and", "or", "not", "null", "like", "in", "database", "databases", "index", "columns", "schema",
    "schemas", "view", "processlist", "variables", "status", "grants", "warnings", "errors", "engine", "triggers",
    "transaction", "returning", "distinct", "having", "union", "count", "sum", "avg", "min", "max", "primary",
    "key", "default", "unique", "references", "constraint", "cascade", "search_path", "to", "all", "full", "create",
    "column", "if", "exists", "plan", "query", "analyze", "verbose", "format", "isolation", "level", "names",
];

/// Whether composer text is SQL (run it) or a natural-language prompt (ask the AI).
/// Heuristic: starts with a SQL keyword (SELECT, WITH, INSERT, UPDATE, DELETE, SHOW, DESCRIBE,
/// EXPLAIN, CREATE, ALTER, DROP, SET, USE, BEGIN, PRAGMA, ...) followed by SQL-ish structure,
/// vs. prose ("show me the 10 newest orders", questions ending in '?', ...).
pub fn looks_like_sql(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with("--") || t.starts_with("/*") {
        return true;
    }
    let toks = sqltok::tokenize(Driver::Postgres, t).tokens;
    let Some(first_idx) = toks.iter().position(|x| !(x.kind == sqltok::Kind::Punct && x.text == "(")) else {
        return false;
    };
    let first = &toks[first_idx];
    if first.kind != sqltok::Kind::Word || !SQL_START.contains(&first.lower.as_str()) {
        return false;
    }
    let rest = &toks[first_idx + 1..];
    if rest.is_empty() {
        // a lone keyword: COMMIT, BEGIN, ROLLBACK are SQL; "show", "explain" alone are not useful
        return matches!(first.lower.as_str(), "commit" | "begin" | "rollback" | "end" | "abort" | "vacuum" | "analyze");
    }
    let mut prose = 0i32;
    let mut sql = 0i32;
    for (k, tok) in rest.iter().enumerate() {
        match tok.kind {
            sqltok::Kind::Word => {
                let w = tok.lower.as_str();
                if (w == "a" || w == "an") && rest.get(k + 1).is_some_and(|n| n.kind == sqltok::Kind::Word) {
                    prose += 1;
                } else if PROSE_WORDS.contains(&w) {
                    prose += 1;
                } else if SQL_WORDS.contains(&w) {
                    sql += 1;
                }
            }
            sqltok::Kind::Ident | sqltok::Kind::Str | sqltok::Kind::Param => sql += 1,
            sqltok::Kind::Punct => {
                if matches!(tok.text.as_str(), "*" | "=" | "(" | "," | ";" | "." | "<" | ">" | "::" | "!" | "|") {
                    sql += 1;
                }
            }
            sqltok::Kind::Number => {}
        }
    }
    if prose == 0 {
        return true;
    }
    if t.ends_with('?') {
        return false;
    }
    sql > prose * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_like_patterns() {
        assert_eq!(quote_literal(Driver::Postgres, r"it's C:\"), r"'it''s C:\'");
        assert_eq!(quote_literal(Driver::Mysql, r"it's C:\"), r"'it''s C:\\'");
        assert_eq!(like_literal(Driver::Postgres, "%", "50%_a", "%"), r"'%50\%\_a%' ESCAPE '\'");
        assert_eq!(like_literal(Driver::Sqlite, "", "x", "%"), r"'x%' ESCAPE '\'");
        // MySQL: the backslash escape itself is doubled inside the literal
        assert_eq!(like_literal(Driver::Mysql, "%", r"a\'b", "%"), r"'%a\\\\''b%' ESCAPE '\\'");
        assert_eq!(find_filter(Driver::Postgres, "name", "contains", "50%", false), r#"CAST("name" AS TEXT) ILIKE '%50\%%' ESCAPE '\'"#);
        assert_eq!(find_filter(Driver::Mysql, "name", "exact", "o'k", true), "BINARY `name` = 'o''k'");
        assert_eq!(find_filter(Driver::Sqlite, "n", "starts_with", "ab", true), r#"instr("n", 'ab') = 1"#);
    }

    #[test]
    fn sql_vs_prose() {
        for s in [
            "select * from orders",
            "SELECT 1",
            "show tables",
            "show create table orders",
            "update orders set status = 'x' where id = 1",
            "use shop",
            "set search_path to public",
            "explain select * from t",
            "commit",
            "with x as (select 1) select * from x",
            "select a.id from a",
            "describe orders",
            "pragma table_info(t)",
        ] {
            assert!(looks_like_sql(s), "{s} should be SQL");
        }
        for s in [
            "show me the 10 newest orders",
            "which customers ordered the most?",
            "update the price of product 5 to 10",
            "select the top 5 customers by revenue",
            "explain this query",
            "how many orders per month",
            "delete all orders from last week",
            "create a table for users with name and email",
            "",
        ] {
            assert!(!looks_like_sql(s), "{s} should be prose");
        }
    }

    #[test]
    fn statements() {
        let sql = "select 1;\nupdate t set a = 1;";
        let r = split_statements(Driver::Mysql, sql);
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].kind, "update");
        assert!(r[1].writes && r[1].no_where);
        assert_eq!(statement_at(Driver::Mysql, sql, 12).unwrap().kind, "update");
        assert_eq!(statement_at(Driver::Mysql, sql, 9).unwrap().kind, "select");
        assert!(format_sql("select a,b from t where x=1").contains("FROM"));
    }
}

/// Whether composer text is valid SQL for the connection's dialect (then it runs as typed);
/// anything else — questions, prose, SQL with a typo — goes to the AI. Every statement must parse.
/// Admin statements the parser does not know (SHOW …, PRAGMA …, FLUSH …) count as SQL when they
/// look like SQL.
pub fn parses_as_sql(driver: Driver, text: &str) -> bool {
    use sqlparser::dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect};
    let t = text.trim();
    if t.is_empty() || t.starts_with('/') || t.ends_with('?') {
        return false;
    }
    let dialect: Box<dyn Dialect> = match driver {
        Driver::Mysql => Box::new(MySqlDialect {}),
        Driver::Postgres => Box::new(PostgreSqlDialect {}),
        Driver::Sqlite => Box::new(SQLiteDialect {}),
    };
    const ADMIN: [&str; 20] = [
        "show", "describe", "desc", "use", "pragma", "set", "call", "analyze", "optimize", "repair", "check", "flush", "kill",
        "grant", "revoke", "lock", "unlock", "vacuum", "reindex", "checksum",
    ];
    let stmts = split_statements(driver, t);
    if stmts.is_empty() {
        return false;
    }
    stmts.iter().all(|s| {
        let sql = s.sql.trim();
        if sql.is_empty() {
            return true;
        }
        if let Ok(parsed) = sqlparser::parser::Parser::parse_sql(dialect.as_ref(), sql) {
            // the parser takes any words after SHOW / SET / EXPLAIN <table> ("show me the newest
            // orders" = SHOW VARIABLE me the …): those must also look like SQL
            let lenient = parsed.iter().any(|st| {
                let name = format!("{st:?}");
                name.starts_with("ShowVariable") || name.starts_with("Set") || name.starts_with("ExplainTable")
            });
            return !lenient || looks_like_sql(sql);
        }
        let first: String = sql.chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase();
        ADMIN.contains(&first.as_str()) && looks_like_sql(sql)
    })
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn valid_sql_runs_everything_else_asks() {
        let sql = [
            (Driver::Mysql, "select * from sales_order limit 10"),
            (Driver::Mysql, "SELECT `sku`, COUNT(*) FROM catalog_product_entity GROUP BY `sku`;"),
            (Driver::Mysql, "show tables"),
            (Driver::Mysql, "SHOW FULL PROCESSLIST"),
            (Driver::Mysql, "update sales_order set status = 'x' where entity_id = 1; select 1"),
            (Driver::Postgres, "select now()::date, '{}'::jsonb"),
            (Driver::Postgres, "with t as (select 1 as a) select a from t"),
            (Driver::Sqlite, "pragma table_info(sales_order)"),
            (Driver::Sqlite, "select 1"),
            (Driver::Mysql, "SET NAMES utf8mb4"),
            (Driver::Mysql, "show create table sales_order"),
            (Driver::Mysql, "describe sales_order"),
            (Driver::Postgres, "explain analyze select * from t where id = 3"),
        ];
        for (d, s) in sql {
            assert!(parses_as_sql(d, s), "should be SQL: {s}");
        }
        let prose = [
            (Driver::Mysql, "how many orders last week"),
            (Driver::Mysql, "show me the 10 newest orders"),
            (Driver::Mysql, "select the best customers"),
            (Driver::Mysql, "selct * from sales_order"),
            (Driver::Mysql, "select * form sales_order"),
            (Driver::Mysql, "update me on yesterday's orders"),
            (Driver::Mysql, "delete all test customers"),
            (Driver::Mysql, "which products have no image?"),
            (Driver::Mysql, "select"),
            (Driver::Mysql, "explain this"),
            (Driver::Mysql, "set up a report of sales"),
            (Driver::Postgres, "orders per month"),
        ];
        for (d, s) in prose {
            assert!(!parses_as_sql(d, s), "should go to the AI: {s}");
        }
    }
}
