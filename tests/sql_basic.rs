//! End-to-end SQL tests: DDL, INSERT, SELECT basics, scalar functions, errors.

use clickhouse_rt::types::Value;
use clickhouse_rt::{Database, QueryResult, StatementResult};

fn setup() -> Database {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE t (id UInt32, name String, score Float64, flag UInt8) ENGINE = Memory",
    )
    .unwrap();
    db.execute(
        "INSERT INTO t VALUES (1, 'alice', 90.5, 1), (2, 'bob', 80.0, 0), (3, 'carol', 70.25, 1), (4, 'dave', 60.0, 0)",
    )
    .unwrap();
    db
}

fn q(db: &mut Database, sql: &str) -> QueryResult {
    db.query(sql).unwrap()
}

fn cells(r: &QueryResult) -> Vec<Vec<String>> {
    r.rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, v)| v.display_for(r.schema[i].dtype))
                .collect()
        })
        .collect()
}

fn assert_rows(r: &QueryResult, expected: &[&[&str]]) {
    let got = cells(r);
    let exp: Vec<Vec<String>> = expected
        .iter()
        .map(|row| row.iter().map(|s| s.to_string()).collect())
        .collect();
    assert_eq!(got, exp);
}

fn assert_err(db: &mut Database, sql: &str, needle: &str) {
    let err = db.execute(sql).expect_err(sql);
    assert!(
        err.message().contains(needle),
        "error for `{}` was `{}`, expected it to contain `{}`",
        sql,
        err.message(),
        needle
    );
}

#[test]
fn create_insert_select_star() {
    let mut db = setup();
    let r = q(&mut db, "SELECT * FROM t ORDER BY id");
    assert_eq!(
        r.column_names(),
        vec!["id", "name", "score", "flag"]
    );
    assert_rows(
        &r,
        &[
            &["1", "alice", "90.5", "1"],
            &["2", "bob", "80", "0"],
            &["3", "carol", "70.25", "1"],
            &["4", "dave", "60", "0"],
        ],
    );
    assert_eq!(r.schema[0].dtype.name(), "UInt32");
    assert_eq!(r.schema[2].dtype.name(), "Float64");
}

#[test]
fn insert_column_list_and_defaults() {
    let mut db = Database::new();
    db.execute("CREATE TABLE t2 (a UInt8, b String, c Int16) ENGINE = Memory")
        .unwrap();
    db.execute("INSERT INTO t2 (a) VALUES (7)").unwrap();
    db.execute("INSERT INTO t2 (c, a) VALUES (-5, 9), (10, 3)")
        .unwrap();
    let r = q(&mut db, "SELECT * FROM t2");
    assert_rows(
        &r,
        &[&["7", "", "0"], &["9", "", "-5"], &["3", "", "10"]],
    );
    assert_err(&mut db, "INSERT INTO t2 (a) VALUES (300)", "Cannot convert");
}

#[test]
fn insert_value_count_and_type_errors() {
    let mut db = setup();
    assert_err(&mut db, "INSERT INTO t VALUES (1, 'x')", "expected 4");
    assert_err(
        &mut db,
        "INSERT INTO t (nope) VALUES (1)",
        "Unknown column 'nope'",
    );
    assert_err(
        &mut db,
        "INSERT INTO t (name, name) VALUES ('a', 'b')",
        "Duplicate column",
    );
    // Column references are not constant expressions in VALUES.
    assert_err(&mut db, "INSERT INTO t (id) VALUES (id)", "not constant");
}

#[test]
fn create_if_not_exists_drop_show_describe() {
    let mut db = setup();
    assert_err(
        &mut db,
        "CREATE TABLE t (x UInt8) ENGINE = Memory",
        "already exists",
    );
    match db
        .execute("CREATE TABLE IF NOT EXISTS t (x UInt8) ENGINE = Memory")
        .unwrap()
    {
        StatementResult::CreateTable { created, .. } => assert!(!created),
        _ => panic!("expected CreateTable"),
    }
    match db.execute("CREATE TABLE db1.other (x UInt8) ENGINE = Memory") {
        Err(e) => assert!(e.message().contains("Database 'db1' doesn't exist")),
        Ok(_) => panic!("expected error"),
    }
    match db
        .execute("CREATE TABLE default.other (x UInt8, y String) ENGINE = Memory")
        .unwrap()
    {
        StatementResult::CreateTable { table, created } => {
            assert_eq!(table, "other");
            assert!(created);
        }
        _ => panic!("expected CreateTable"),
    }

    let shown = q(&mut db, "SHOW TABLES");
    assert_rows(&shown, &[&["other"], &["t"]]);

    let desc = q(&mut db, "DESCRIBE TABLE other");
    assert_eq!(desc.column_names(), vec!["name", "type"]);
    assert_rows(&desc, &[&["x", "UInt8"], &["y", "String"]]);

    match db.execute("DROP TABLE other").unwrap() {
        StatementResult::DropTable { existed, .. } => assert!(existed),
        _ => panic!("expected DropTable"),
    }
    assert_err(&mut db, "DROP TABLE other", "doesn't exist");
    match db.execute("DROP TABLE IF EXISTS other").unwrap() {
        StatementResult::DropTable { existed, .. } => assert!(!existed),
        _ => panic!("expected DropTable"),
    }
}

#[test]
fn where_and_order_by() {
    let mut db = setup();
    let r = q(&mut db, "SELECT name FROM t WHERE flag = 1 ORDER BY id DESC");
    assert_rows(&r, &[&["carol"], &["alice"]]);

    // AND binds tighter than OR.
    let r = q(&mut db, "SELECT id FROM t WHERE id = 1 OR id = 3 AND flag = 0 ORDER BY id");
    assert_rows(&r, &[&["1"]]);

    // NOT applies to the comparison.
    let r = q(&mut db, "SELECT id FROM t WHERE NOT id = 1 ORDER BY id");
    assert_rows(&r, &[&["2"], &["3"], &["4"]]);

    // <> is an alias for !=.
    let r = q(&mut db, "SELECT id FROM t WHERE id <> 2 AND id <= 3 ORDER BY id");
    assert_rows(&r, &[&["1"], &["3"]]);
}

#[test]
fn order_by_multi_key_expression_and_limits() {
    let mut db = setup();
    let r = q(&mut db, "SELECT id FROM t ORDER BY flag ASC, score DESC");
    assert_rows(&r, &[&["2"], &["4"], &["1"], &["3"]]);

    let r = q(&mut db, "SELECT id FROM t ORDER BY id DESC LIMIT 2 OFFSET 1");
    assert_rows(&r, &[&["3"], &["2"]]);

    // MySQL-style LIMIT offset, count
    let r = q(&mut db, "SELECT id FROM t ORDER BY id LIMIT 1, 2");
    assert_rows(&r, &[&["2"], &["3"]]);

    // Ordinal ORDER BY
    let r = q(&mut db, "SELECT name, score FROM t ORDER BY 2 ASC LIMIT 1");
    assert_rows(&r, &[&["dave", "60"]]);

    // LIMIT 0 and OFFSET past the end produce empty results with the schema.
    let r = q(&mut db, "SELECT id, name FROM t LIMIT 0");
    assert_eq!(r.num_rows(), 0);
    assert_eq!(r.column_names(), vec!["id", "name"]);
    let r = q(&mut db, "SELECT id FROM t LIMIT 5 OFFSET 10");
    assert_eq!(r.num_rows(), 0);
}

#[test]
fn order_by_alias_and_non_selected_column() {
    let mut db = setup();
    let r = q(&mut db, "SELECT name AS n FROM t ORDER BY score DESC");
    assert_eq!(r.column_names(), vec!["n"]);
    assert_rows(&r, &[&["alice"], &["bob"], &["carol"], &["dave"]]);
    let r = q(&mut db, "SELECT name AS n FROM t ORDER BY n LIMIT 1");
    assert_rows(&r, &[&["alice"]]);

    // Unknown ORDER BY position
    assert_err(&mut db, "SELECT id FROM t ORDER BY 9", "not in the select list");
}

#[test]
fn select_without_from() {
    let mut db = Database::new();
    let r = q(
        &mut db,
        "SELECT 1 + 2 * 3 AS a, 'x' AS b, 7 / 2 AS c, 7 % 4 AS d, true AS e, false AS f",
    );
    assert_rows(&r, &[&["7", "x", "3.5", "3", "1", "0"]]);
    assert_eq!(r.schema[2].dtype.name(), "Float64");
    assert_eq!(r.schema[3].dtype.name(), "UInt64");
    assert_err(&mut db, "SELECT * ", "requires a FROM clause");
}

#[test]
fn arithmetic_precedence_and_result_types() {
    let mut db = setup();
    let r = q(
        &mut db,
        "SELECT id / 2 AS h, id % 2 AS m, -id AS neg, id * 1.5 AS f, 10 - 2 - 3 AS left_assoc FROM t WHERE id = 3",
    );
    assert_rows(&r, &[&["1.5", "1", "-3", "4.5", "5"]]);
    assert_eq!(r.schema[0].dtype.name(), "Float64");
    assert_eq!(r.schema[1].dtype.name(), "UInt64");
    assert_eq!(r.schema[2].dtype.name(), "Int64");
    assert_eq!(r.schema[3].dtype.name(), "Float64");

    // Signed + unsigned promotes to Int64; 1 / 0 yields infinity.
    let r = q(&mut db, "SELECT -2 + id AS x, 1 / 0 AS inf, -1 / 0 AS ninf FROM t WHERE id = 2");
    assert_eq!(r.schema[0].dtype.name(), "Int64");
    assert_rows(&r, &[&["0", "inf", "-inf"]]);
    assert_eq!(r.rows[0][0], Value::Int(0));

    assert_err(&mut db, "SELECT id % 0 FROM t", "Division by zero");
    assert_err(&mut db, "SELECT 'a' + 1", "Illegal types");
}

#[test]
fn comparisons_and_logic() {
    let mut db = Database::new();
    let r = q(
        &mut db,
        "SELECT 1 = 1.0 AS a, 2 > 1.5 AS b, 'a' < 'b' AS c, 2 != 2 AS d, NOT 0 AS e, 1 AND 2 AS f, 0 OR 3 AS g, 1 AND 0 OR 1 AS h",
    );
    assert_rows(&r, &[&["1", "1", "1", "0", "1", "1", "1", "1"]]);
    assert_err(&mut db, "SELECT 1 = 'x'", "Cannot compare");
    assert_err(&mut db, "SELECT 's' AND 1", "logical operator AND");
}

#[test]
fn string_functions_and_like() {
    let mut db = Database::new();
    let r = q(
        &mut db,
        "SELECT length('héllo') AS bytes, lengthUTF8('héllo') AS chars, lower('Hi') AS lo, upper('Hi') AS up, \
         concat('a', '-', 'b') AS cc, substring('abcdef', 2, 3) AS s1, substring('abcdef', -2) AS s2, \
         substring('abcdef', 2) AS s3, position('hello', 'll') AS p1, position('hello', 'zz') AS p2, \
         startsWith('hello', 'he') AS sw, endsWith('hello', 'lo') AS ew, 'abc' LIKE 'a%c' AS l1, \
         'abc' LIKE '_b_' AS l2, 'abc' LIKE 'a' AS l3, 'abc' LIKE '%' AS l4",
    );
    assert_rows(
        &r,
        &[&[
            "6", "5", "hi", "HI", "a-b", "bcd", "ef", "bcdef", "3", "0", "1", "1", "1", "1", "0", "1",
        ]],
    );

    let mut db = setup();
    let r = q(&mut db, "SELECT name FROM t WHERE name LIKE '%o%' ORDER BY name");
    assert_rows(&r, &[&["bob"], &["carol"]]);
    let r = q(&mut db, "SELECT name FROM t WHERE NOT name LIKE '_o%' ORDER BY name");
    assert_rows(&r, &[&["alice"], &["carol"], &["dave"]]);
    assert_err(&mut db, "SELECT id LIKE 'x' FROM t", "LIKE requires String");
}

#[test]
fn numeric_functions() {
    let mut db = Database::new();
    let r = q(
        &mut db,
        "SELECT abs(-7) AS a1, abs(-2.5) AS a2, round(3.14159) AS r0, round(3.14159, 2) AS r2, \
         round(1234.5678, -2) AS rneg, floor(1.9) AS fl, ceil(1.1) AS ce, ceil(-1.1) AS cneg, \
         intdiv(7, 2) AS id1, intdiv(-7, 2) AS id2, modulo(7, 4) AS md1, modulo(-7, 4) AS md2, \
         if(1 < 2, 'yes', 'no') AS f1, if(0, 1, 2.5) AS f2",
    );
    assert_rows(
        &r,
        &[&[
            "7", "2.5", "3", "3.14", "1200", "1", "2", "-1", "3", "-3", "3", "-3", "yes", "2.5",
        ]],
    );
    assert_eq!(r.schema[0].dtype.name(), "Int64");
    assert_eq!(r.schema[1].dtype.name(), "Float64");
    assert_eq!(r.schema[12].dtype.name(), "String");
    assert_eq!(r.schema[13].dtype.name(), "Float64");
    assert_err(&mut db, "SELECT intdiv(1, 0)", "Division by zero");
    assert_err(&mut db, "SELECT intdiv(1.5, 2)", "integer arguments");
}

#[test]
fn casts_and_to_functions() {
    let mut db = Database::new();
    let r = q(
        &mut db,
        "SELECT CAST('42' AS UInt16) AS a, toInt64('-7') AS b, toFloat64('2.5') AS c, \
         toString(42) AS d, toString(3.5) AS e, toUInt8(3.9) AS f, CAST(5 AS Float32) AS g",
    );
    assert_rows(&r, &[&["42", "-7", "2.5", "42", "3.5", "3", "5"]]);
    assert_eq!(r.schema[0].dtype.name(), "UInt16");
    assert_eq!(r.schema[1].dtype.name(), "Int64");
    assert_eq!(r.schema[2].dtype.name(), "Float64");
    assert_eq!(r.schema[3].dtype.name(), "String");
    assert_eq!(r.schema[5].dtype.name(), "UInt8");
    assert_eq!(r.schema[6].dtype.name(), "Float32");
    assert_err(&mut db, "SELECT toUInt8(300)", "Cannot convert");
    assert_err(&mut db, "SELECT CAST('abc' AS Int32)", "Cannot convert");
    assert_err(&mut db, "SELECT -1 = 0 AND toUInt64(-1)", "Cannot convert");
}

#[test]
fn distinct_select() {
    let mut db = setup();
    let r = q(&mut db, "SELECT DISTINCT flag FROM t ORDER BY flag");
    assert_eq!(r.column_names(), vec!["flag"]);
    assert_rows(&r, &[&["0"], &["1"]]);

    let r = q(
        &mut db,
        "SELECT DISTINCT flag, id > 2 AS high FROM t ORDER BY high, flag",
    );
    assert_rows(&r, &[&["0", "0"], &["1", "0"], &["0", "1"], &["1", "1"]]);

    // DISTINCT requires ORDER BY expressions to be selected.
    assert_err(
        &mut db,
        "SELECT DISTINCT flag FROM t ORDER BY id",
        "must be present in the select list",
    );
}

#[test]
fn aliases_in_select_group_and_order() {
    let mut db = setup();
    // A later select item may reference an earlier alias.
    let r = q(&mut db, "SELECT id + 1 AS x, x * 2 AS y FROM t WHERE id = 1");
    assert_eq!(r.column_names(), vec!["x", "y"]);
    assert_rows(&r, &[&["2", "4"]]);

    // Identity alias and ORDER BY alias.
    let r = q(&mut db, "SELECT id AS id FROM t ORDER BY id LIMIT 1");
    assert_rows(&r, &[&["1"]]);

    // Duplicate alias is rejected.
    assert_err(&mut db, "SELECT id AS a, name AS a FROM t", "Duplicate alias");
}

#[test]
fn qualified_identifiers_and_table_alias() {
    let mut db = setup();
    let r = q(&mut db, "SELECT t.id, t.name FROM t WHERE t.id = 2");
    assert_eq!(r.column_names(), vec!["id", "name"]);
    assert_rows(&r, &[&["2", "bob"]]);

    let r = q(&mut db, "SELECT x.name AS n FROM t AS x WHERE x.id = 3");
    assert_rows(&r, &[&["carol"]]);
    assert_err(&mut db, "SELECT other.id FROM t", "Unknown identifier 'other.id'");
    assert_err(&mut db, "SELECT nope FROM t", "Unknown identifier 'nope'");
}

#[test]
fn insert_select_and_errors() {
    let mut db = setup();
    db.execute("CREATE TABLE t2 (id UInt64, name String, extra UInt8) ENGINE = Memory")
        .unwrap();
    db.execute("INSERT INTO t2 (id, name) SELECT id, name FROM t WHERE flag = 1")
        .unwrap();
    let r = q(&mut db, "SELECT * FROM t2 ORDER BY id");
    assert_rows(&r, &[&["1", "alice", "0"], &["3", "carol", "0"]]);

    assert_err(
        &mut db,
        "INSERT INTO t2 SELECT id, name FROM t",
        "expected 3 result columns, got 2",
    );

    // INSERT SELECT with no rows inserts nothing.
    db.execute("INSERT INTO t2 (id, name) SELECT id, name FROM t WHERE id > 100")
        .unwrap();
    assert_eq!(q(&mut db, "SELECT count() FROM t2").rows[0][0], Value::UInt(2));
}

#[test]
fn script_and_single_statement_execution() {
    let mut db = setup();
    assert_err(&mut db, "SELECT 1; SELECT 2", "single statement");
    let results = db
        .execute_script("SELECT 1 AS a; SELECT 2 AS b;;SELECT count() FROM t;")
        .unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(cells(results[0].as_query().unwrap()), vec![vec!["1"]]);
    assert_eq!(cells(results[1].as_query().unwrap()), vec![vec!["2"]]);
    assert_err(&mut db, "   ", "Empty query");
    assert_err(&mut db, "SELECT 1 2", "Unexpected");
}

#[test]
fn explain_plan_for_memory_table() {
    let mut db = setup();
    let r = q(
        &mut db,
        "EXPLAIN SELECT name, count() AS c FROM t WHERE flag = 1 GROUP BY name ORDER BY c DESC LIMIT 2",
    );
    assert_eq!(r.column_names(), vec!["explain"]);
    let text: Vec<String> = r.rows.iter().map(|row| row[0].to_plain_string()).collect();
    let joined = text.join("\n");
    assert!(joined.contains("ReadFromMemory (t)"), "{}", joined);
    assert!(joined.contains("Aggregating"), "{}", joined);
    assert!(joined.contains("Filter: t.flag = 1"), "{}", joined);
    assert!(joined.contains("Sorting:"), "{}", joined);
    assert!(joined.contains("Limit: 2"), "{}", joined);
    assert_eq!(r.stats.total_parts, 0, "EXPLAIN must not execute the query");
    assert_err(&mut db, "EXPLAIN INSERT INTO t (id) VALUES (1)", "only supported for SELECT");
}

#[test]
fn parse_level_errors() {
    let mut db = Database::new();
    assert_err(&mut db, "SELEC 1", "Unsupported or invalid statement");
    assert_err(&mut db, "SELECT 'abc", "Unterminated string literal");
    assert_err(&mut db, "SELECT 1 /* open", "Unterminated block comment");
    assert_err(&mut db, "SELECT $", "Unexpected character");
    assert_err(&mut db, "SELECT FROM t", "Expected expression");
    assert_err(&mut db, "SELECT (1 + 2", "Expected ')'");
    assert_err(
        &mut db,
        "CREATE TABLE x (a Decimal(10, 2)) ENGINE = Memory",
        "Parameterized data type 'Decimal' is not supported",
    );
    assert_err(
        &mut db,
        "CREATE TABLE x (a UInt8) ENGINE = Log",
        "Unsupported table engine 'Log'",
    );
    assert_err(
        &mut db,
        "CREATE TABLE x (a UInt8) ENGINE = MergeTree",
        "requires an ORDER BY clause",
    );
    assert_err(
        &mut db,
        "CREATE TABLE x (a UInt8) ENGINE = Memory ORDER BY a",
        "ORDER BY is only supported for the MergeTree engine",
    );
    assert_err(
        &mut db,
        "CREATE TABLE x (a UInt8, a String) ENGINE = Memory",
        "Duplicate column 'a'",
    );
    assert_err(
        &mut db,
        "CREATE TABLE x (__chrt_key0 UInt8) ENGINE = Memory",
        "reserved prefix",
    );
    assert_err(&mut db, "SELECT 1; garbage", "Unsupported or invalid statement");
}

#[test]
fn semantic_errors() {
    let mut db = setup();
    assert_err(&mut db, "SELECT * FROM missing", "Table missing doesn't exist");
    assert_err(&mut db, "SELECT median(id) FROM t", "Unknown function 'median'");
    assert_err(
        &mut db,
        "SELECT id, count() FROM t",
        "is not under an aggregate function and not in GROUP BY",
    );
    assert_err(&mut db, "SELECT sum(name) FROM t", "requires a numeric argument");
    assert_err(&mut db, "SELECT count(name, id) FROM t", "expects at most 1 argument");
    assert_err(&mut db, "SELECT sum(*) FROM t", "does not support '*'");
    assert_err(&mut db, "SELECT sum() FROM t", "expects exactly 1 argument");
    assert_err(
        &mut db,
        "SELECT sum(count()) FROM t",
        "cannot contain aggregate functions",
    );
    assert_err(&mut db, "SELECT count() FROM t GROUP BY count()", "found in GROUP BY");
    assert_err(&mut db, "SELECT id FROM t WHERE name", "WHERE condition must be numeric");
    assert_err(&mut db, "SELECT id FROM t HAVING name", "HAVING condition must be numeric");
    assert_err(&mut db, "SELECT sum(DISTINCT id) FROM t", "only supported in count(DISTINCT x)");
    assert_err(&mut db, "SELECT count(DISTINCT *) FROM t", "non-star argument");
    assert_err(&mut db, "SELECT 1 + 'a'", "Illegal types");
    assert_err(&mut db, "SELECT -'a'", "unary minus");
    assert_err(&mut db, "SELECT NULL", "NULL literals are not supported");
    assert_err(&mut db, "SELECT id FROM t LIMIT -1", "Expected a non-negative integer");
    assert_err(&mut db, "SELECT DISTINCT id FROM t ORDER BY nope", "Unknown identifier 'nope'");
}

#[test]
fn pretty_format_output() {
    let mut db = setup();
    let r = q(&mut db, "SELECT id, name FROM t WHERE id <= 2 ORDER BY id");
    let text = clickhouse_rt::format::format_pretty(&r);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].starts_with('┌'));
    assert!(lines[1].starts_with('│'));
    assert!(lines[3].starts_with('└'));
    assert!(text.contains("alice"));
    assert_eq!(format_pretty_empty(), "");
}

fn format_pretty_empty() -> String {
    let r = QueryResult {
        schema: vec![],
        rows: vec![],
        stats: Default::default(),
    };
    clickhouse_rt::format::format_pretty(&r)
}
