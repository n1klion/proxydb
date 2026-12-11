//! Validation of user SQL before it reaches ClickHouse.
//!
//! Two layers, both based on ClickHouse's own grammar:
//!
//! 1. [`check_sql`] — on tokens from the ported ClickHouse lexer ([`crate::lexer`]):
//!    a single statement, an allowed leading keyword, no `INTO OUTFILE`, no
//!    `FORMAT` clause, no denied function names. Cheap, no round-trip.
//! 2. [`check_ast`] — on the server's own parse tree (`EXPLAIN AST <query>`, which
//!    parses without executing): allowed statement type at the root and every
//!    `Function <name>` node checked against the function policy. This is the
//!    authoritative check: the tree comes from the same parser that will run the query.
//!
//! On top of that every request is sent with `readonly=1`, so the server itself
//! rejects writes, DDL and setting changes whatever the credentials allow.

use std::collections::HashSet;

use crate::lexer::{Token, TokenType, tokenize};

/// Where to point users who need table functions that are denied today.
pub const TABLE_FUNCTIONS_ISSUE: &str = "https://github.com/n1klion/proxydb/issues/2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlError {
    /// Forbidden by policy.
    Denied(String),
    /// Malformed / unsupported input.
    Invalid(String),
}

/// Leading keywords of statements that only read.
const ALLOWED_LEADING: &[&str] = &[
    "SELECT", "WITH", "FROM", "SHOW", "DESCRIBE", "DESC", "EXISTS", "EXPLAIN",
];

/// Table functions that only read local data (or generate it). Any other table function
/// known to the server is denied, so new external integrations are blocked by default.
const SAFE_TABLE_FUNCTIONS: &[&str] = &[
    "numbers",
    "numbers_mt",
    "zeros",
    "zeros_mt",
    "values",
    "generaterandom",
    "generateseries",
    "generate_series",
    "primes",
    "null",
    "view",
    "viewifpermitted",
    "viewexplain",
    "merge",
    "loop",
    "dictionary",
    "mergetreeindex",
    "mergetreeprojection",
    "mergetreetextindex",
    "mergetreeanalyzeindexes",
    "mergetreeanalyzeindexesuuid",
    "fuzzjson",
    "fuzzquery",
    "format",
    "timeseriesdata",
    "timeseriestags",
    "timeseriesmetrics",
    "timeseriesselector",
    "prometheusquery",
    "prometheusqueryrange",
];

/// Functions (table or scalar) that read server files or reach other systems.
/// Checked even when the server's list of table functions is unavailable.
const DENIED_FUNCTIONS: &[&str] = &[
    "file",
    "filecluster",
    "url",
    "urlcluster",
    "gcs",
    "oss",
    "cosn",
    "hive",
    "jdbc",
    "odbc",
    "sqlite",
    "ytsaurus",
    "input",
    "catboostevaluate",
];

/// Families of external table functions (`s3Cluster`, `icebergS3`, `remoteSecure`, ...).
const DENIED_PREFIXES: &[&str] = &[
    "s3",
    "hdfs",
    "azureblob",
    "iceberg",
    "deltalake",
    "hudi",
    "paimon",
    "arrowflight",
    "remote",
    "cluster",
    "mysql",
    "postgres",
    "mongo",
    "redis",
    "executable",
];

/// Function policy. `table_functions` is `system.table_functions` of the server (may be empty).
pub fn check_function(name: &str, table_functions: &HashSet<String>) -> Result<(), SqlError> {
    let lower = name.to_ascii_lowercase();
    let denied = DENIED_FUNCTIONS.contains(&lower.as_str())
        || DENIED_PREFIXES.iter().any(|p| lower.starts_with(p))
        || (table_functions.contains(&lower) && !SAFE_TABLE_FUNCTIONS.contains(&lower.as_str()));
    if denied {
        return Err(SqlError::Denied(format!(
            "function {name}() is not allowed: it reads server files or reaches external systems \
             (see {TABLE_FUNCTIONS_ISSUE})"
        )));
    }
    Ok(())
}

fn text<'a>(sql: &'a str, t: &Token) -> &'a str {
    &sql[t.begin..t.end]
}

fn word_is(sql: &str, t: &Token, kw: &str) -> bool {
    t.kind == TokenType::BareWord && text(sql, t).eq_ignore_ascii_case(kw)
}

/// Identifier text of a bare word or a quoted identifier (quotes and escapes removed).
fn ident(sql: &str, t: &Token) -> Option<String> {
    match t.kind {
        TokenType::BareWord => Some(text(sql, t).to_string()),
        TokenType::QuotedIdentifier => {
            let raw = text(sql, t);
            let (open, close) = if raw.starts_with('\u{201C}') {
                ("\u{201C}", "\u{201D}")
            } else {
                (&raw[..1], &raw[raw.len() - 1..])
            };
            let inner = raw.strip_prefix(open)?.strip_suffix(close)?;
            let q = open.chars().next()?;
            let mut out = String::new();
            let mut chars = inner.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(n) = chars.next() {
                        out.push(n);
                    }
                } else if c == q && chars.peek() == Some(&q) {
                    chars.next();
                    out.push(q);
                } else {
                    out.push(c);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Lexer-level checks. Returns the statement to send (without trailing `;` and comments after it).
pub fn check_sql(sql: &str) -> Result<String, SqlError> {
    let all = tokenize(sql);
    if let Some(bad) = all.iter().find(|t| t.kind.is_error()) {
        return Err(SqlError::Invalid(format!(
            "syntax error at position {}: {}",
            bad.begin + 1,
            bad.kind.error_description()
        )));
    }
    let toks: Vec<Token> = all.into_iter().filter(|t| t.kind.is_significant()).collect();

    // One statement: everything after the first `;` must be `;`.
    let cut = toks.iter().position(|t| t.kind == TokenType::Semicolon);
    let (toks, end) = match cut {
        Some(i) => {
            if toks[i..].iter().any(|t| t.kind != TokenType::Semicolon) {
                return Err(SqlError::Denied("only one statement per query is allowed".into()));
            }
            (&toks[..i], toks[i].begin)
        }
        None => (&toks[..], sql.len()),
    };
    if toks.is_empty() {
        return Err(SqlError::Invalid("empty query".into()));
    }
    if toks.iter().any(|t| t.kind == TokenType::VerticalDelimiter) {
        return Err(SqlError::Invalid(
            "\\G is a clickhouse-client feature; use --format".into(),
        ));
    }

    let first = toks
        .iter()
        .find(|t| t.kind != TokenType::OpeningRoundBracket)
        .ok_or_else(|| SqlError::Invalid("empty query".into()))?;
    let leading = if first.kind == TokenType::BareWord {
        text(sql, first).to_ascii_uppercase()
    } else {
        String::new()
    };
    if !ALLOWED_LEADING.contains(&leading.as_str()) {
        let shown = if leading.is_empty() {
            text(sql, first).to_string()
        } else {
            leading
        };
        return Err(SqlError::Denied(format!(
            "{shown} statements are not allowed: only SELECT/WITH, SHOW, DESCRIBE, EXISTS and EXPLAIN (read-only proxy)"
        )));
    }

    let mut depth: i32 = 0;
    for (i, t) in toks.iter().enumerate() {
        let next = toks.get(i + 1);
        match t.kind {
            TokenType::OpeningRoundBracket | TokenType::OpeningSquareBracket => depth += 1,
            TokenType::ClosingRoundBracket | TokenType::ClosingSquareBracket => depth -= 1,
            _ => {}
        }
        // `SETTINGS name = value`: the daemon owns settings (time limit, readonly). `SHOW SETTINGS` is fine.
        if word_is(sql, t, "SETTINGS")
            && next.is_some_and(|n| matches!(n.kind, TokenType::BareWord | TokenType::QuotedIdentifier))
            && toks.get(i + 2).is_some_and(|a| a.kind == TokenType::Equals)
        {
            return Err(SqlError::Denied(
                "SETTINGS clause is not allowed: the daemon controls query settings (use --timeout for the time limit)"
                    .into(),
            ));
        }
        if word_is(sql, t, "INTO") && next.is_some_and(|n| word_is(sql, n, "OUTFILE")) {
            return Err(SqlError::Denied("INTO OUTFILE is not allowed".into()));
        }
        // `FORMAT <name>` closes a statement (optionally followed by SETTINGS).
        if depth == 0
            && word_is(sql, t, "FORMAT")
            && next.is_some_and(|n| matches!(n.kind, TokenType::BareWord | TokenType::QuotedIdentifier))
            && toks.get(i + 2).is_none_or(|a| word_is(sql, a, "SETTINGS"))
        {
            return Err(SqlError::Denied(
                "FORMAT clause is not allowed: proxydb sets the output format (use --format)".into(),
            ));
        }
        if next.is_some_and(|n| n.kind == TokenType::OpeningRoundBracket)
            && let Some(name) = ident(sql, t)
        {
            check_function(&name, &HashSet::new())?;
        }
    }
    Ok(sql[..end].trim().to_string())
}

/// Names of `Function` nodes in `EXPLAIN AST` output.
fn ast_function_name(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("Function ")?;
    let cut = [" (alias ", " (children "]
        .iter()
        .filter_map(|m| rest.find(m))
        .min()
        .unwrap_or(rest.len());
    Some(rest[..cut].trim())
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn node(line: &str) -> &str {
    line.trim_start().split([' ', '(']).next().unwrap_or("")
}

fn is_read_root(n: &str) -> bool {
    ["Select", "Show", "Describe", "Exists"]
        .iter()
        .any(|p| n.starts_with(p))
}

/// Whether the parse tree has a `Set` node (a `SETTINGS` clause). User SQL cannot contain
/// SETTINGS (denied by [`check_sql`]), so a `Set` node can only be the clause proxydb appended.
pub fn has_settings_node(lines: &[String]) -> bool {
    lines.iter().any(|l| node(l) == "Set")
}

/// Server-side parse tree check (`EXPLAIN AST` lines).
pub fn check_ast(lines: &[String], table_functions: &HashSet<String>) -> Result<(), SqlError> {
    let root = lines
        .first()
        .ok_or_else(|| SqlError::Invalid("empty parse tree from server".into()))?;
    let root_node = node(root);
    if root_node == "Explain" {
        // Only EXPLAIN of a SELECT (direct children: the query, maybe explain options).
        for l in lines.iter().skip(1).filter(|l| indent(l) == 1) {
            let n = node(l);
            if !(n.starts_with("Select") || n == "Set" || n == "ExpressionList") {
                return Err(SqlError::Denied(format!(
                    "EXPLAIN of {n} is not allowed: only EXPLAIN of SELECT"
                )));
            }
        }
    } else if !is_read_root(root_node) {
        return Err(SqlError::Denied(format!(
            "{root_node} statements are not allowed: only SELECT/WITH, SHOW, DESCRIBE, EXISTS and EXPLAIN (read-only proxy)"
        )));
    }
    for l in lines {
        if let Some(name) = ast_function_name(l) {
            check_function(name, table_functions)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied(sql: &str) -> bool {
        matches!(check_sql(sql), Err(SqlError::Denied(_)))
    }

    #[test]
    fn allows_reads() {
        for q in [
            "SELECT 1",
            "  select * from db.t where id = {id:UInt64} order by id limit 5;  ",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "(SELECT 1) UNION ALL (SELECT 2)",
            "FROM t SELECT a",
            "SHOW TABLES FROM app",
            "DESCRIBE TABLE app.t",
            "DESC app.t",
            "EXISTS TABLE app.t",
            "EXPLAIN PIPELINE SELECT 1",
            "SELECT format('{}', 1)",
            "SELECT format, x FROM t",
            "SELECT * FROM numbers(10)",
            "SELECT 'url(' || 'x'",
            "SELECT URLHierarchy('http://x/a')",
            "SELECT 1 -- ; DROP TABLE t",
        ] {
            assert!(check_sql(q).is_ok(), "{q}: {:?}", check_sql(q));
        }
        assert_eq!(check_sql("SELECT 1;; -- bye").unwrap(), "SELECT 1");
    }

    #[test]
    fn denies_writes_and_admin() {
        for q in [
            "INSERT INTO t VALUES (1)",
            "ALTER TABLE t DELETE WHERE 1",
            "DELETE FROM t WHERE 1",
            "DROP TABLE t",
            "TRUNCATE t",
            "CREATE TABLE t (a UInt8) ENGINE=Memory",
            "RENAME TABLE a TO b",
            "OPTIMIZE TABLE t",
            "KILL QUERY WHERE 1",
            "SYSTEM DROP DNS CACHE",
            "SET max_threads = 1",
            "GRANT SELECT ON *.* TO u",
            "BACKUP TABLE t TO Disk('d', 'x')",
            "ATTACH TABLE t",
            "DETACH TABLE t",
            "USE system",
            "CHECK TABLE t",
            "UNDROP TABLE t",
            "EXCHANGE TABLES a AND b",
        ] {
            assert!(denied(q), "{q}");
        }
    }

    #[test]
    fn single_statement_only() {
        assert!(denied("SELECT 1; DROP TABLE t"));
        assert!(denied("SELECT 1; SELECT 2"));
        // `;` inside strings, comments and heredocs is not a separator — like the server.
        assert!(check_sql("SELECT ';' , $$;$$ /* ; */ # ;\n").is_ok());
    }

    #[test]
    fn denies_outfile_and_format() {
        assert!(denied("SELECT 1 INTO OUTFILE 'x.csv'"));
        assert!(denied("SELECT 1 FORMAT CSV"));
        assert!(denied("SELECT 1 FORMAT `JSON` SETTINGS x = 1"));
        assert!(denied("SELECT 1 SETTINGS max_execution_time = 1000"));
        assert!(denied("SELECT * FROM t SETTINGS readonly=0, x=1"));
        assert!(check_sql("SHOW SETTINGS LIKE 'max_%'").is_ok());
    }

    #[test]
    fn denies_external_functions_anywhere() {
        for q in [
            "SELECT * FROM url('http://x', CSV)",
            "SELECT * FROM `url`('http://x', CSV)",
            "SELECT * FROM \"s3\"('http://x')",
            "SELECT * FROM t JOIN remote('h', db.t) USING id",
            "SELECT * FROM t WHERE id IN (SELECT id FROM cluster('c', db.t))",
            "SELECT file('/etc/passwd')",
            "SELECT x -> file(x)",
            "SELECT * FROM s3Cluster('c', 'u')",
            "SELECT * FROM icebergS3('u')",
            "SELECT * FROM mysql('h', 'd', 't', 'u', 'p')",
            "SELECT * FROM postgresql('h', 'd', 't', 'u', 'p')",
            "SELECT * FROM executable('x.sh', CSV, 'a UInt8')",
            "SELECT * FROM url /* c */ ('http://x', CSV)",
        ] {
            assert!(denied(q), "{q}");
        }
    }

    #[test]
    fn lexer_tricks_do_not_hide_text() {
        // ClickHouse treats `# ` as a comment: what follows on the next line is real SQL.
        assert!(denied("SELECT 1 # '\n; DROP TABLE t -- '"));
        // Nested comments: the server closes the comment only at the second `*/`.
        assert!(check_sql("SELECT 1 /* /* */ url('x') */").is_ok());
        assert!(denied("SELECT 1 /* /* */ */ , url('x')"));
        // Heredoc hides quotes from the server; it must hide them from us as well.
        assert!(denied("SELECT $$'$$, url('x') -- '"));
        // Unterminated strings / comments are syntax errors, not silently accepted.
        assert!(matches!(check_sql("SELECT 'x"), Err(SqlError::Invalid(_))));
        assert!(matches!(check_sql("SELECT /* x"), Err(SqlError::Invalid(_))));
    }

    fn lines(s: &str) -> Vec<String> {
        s.lines().map(str::to_string).collect()
    }

    #[test]
    fn ast_checks() {
        let tf: HashSet<String> = ["url", "numbers", "mynewlake", "merge"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let ok = lines(
            "SelectWithUnionQuery (children 1)\n ExpressionList (children 1)\n  SelectQuery (children 2)\n   TablesInSelectQuery (children 1)\n    Function numbers (children 1)",
        );
        assert!(check_ast(&ok, &tf).is_ok());
        let tf_call = lines("SelectWithUnionQuery (children 1)\n Function mynewlake (alias x) (children 1)");
        assert!(matches!(check_ast(&tf_call, &tf), Err(SqlError::Denied(_))));
        let kill = lines("KillQueryQuery Literal_UInt64_1 ASYNC (children 1)\n Literal UInt64_1");
        assert!(matches!(check_ast(&kill, &tf), Err(SqlError::Denied(_))));
        let show = lines("ShowTables (children 1)\n Identifier default");
        assert!(check_ast(&show, &tf).is_ok());
        let explain_ok = lines("Explain EXPLAIN PIPELINE (children 1)\n SelectWithUnionQuery (children 1)");
        assert!(check_ast(&explain_ok, &tf).is_ok());
        let explain_bad = lines("Explain EXPLAIN (children 1)\n InsertQuery (children 1)");
        assert!(matches!(check_ast(&explain_bad, &tf), Err(SqlError::Denied(_))));
        assert!(has_settings_node(&lines(
            "SelectWithUnionQuery (children 1)\n ExpressionList (children 2)\n  SelectQuery (children 2)\n   Set"
        )));
        assert!(!has_settings_node(&ok));
        let spaced = lines("SelectWithUnionQuery\n    Function file (children 1)");
        assert!(matches!(check_ast(&spaced, &tf), Err(SqlError::Denied(_))));
    }
}
