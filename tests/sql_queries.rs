//! End-to-end SQL tests for aggregation, joins, DISTINCT, multi-block runs.

use clickhouse_rt::types::Value;
use clickhouse_rt::{Database, QueryResult};

fn sales_db() -> Database {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE sales (region String, product String, amount UInt32, qty UInt8) ENGINE = Memory",
    )
    .unwrap();
    db.execute(
        "INSERT INTO sales VALUES \
         ('east', 'apple', 10, 2), ('east', 'pear', 20, 1), ('west', 'apple', 30, 3), \
         ('west', 'apple', 40, 4), ('north', 'pear', 5, 5), ('north', 'apple', 15, 1), \
         ('south', 'plum', 7, 7)",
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
fn global_aggregates() {
    let mut db = sales_db();
    let r = q(
        &mut db,
        "SELECT count() AS c, sum(amount) AS s, avg(amount) AS a, min(amount) AS mn, max(amount) AS mx, \
         uniq(region) AS u, uniqExact(product) AS up, count(DISTINCT region) AS udr, \
         any(region) AS first, anyLast(region) AS last FROM sales",
    );
    assert_eq!(r.column_names().len(), 10);
    let row = &r.rows[0];
    assert_eq!(row[0], Value::UInt(7));
    assert_eq!(row[1], Value::UInt(127));
    match row[2] {
        Value::Float(f) => assert!((f - 127.0 / 7.0).abs() < 1e-12),
        ref other => panic!("avg type {:?}", other),
    }
    assert_eq!(row[3], Value::UInt(5));
    assert_eq!(row[4], Value::UInt(40));
    assert_eq!(row[5], Value::UInt(4));
    assert_eq!(row[6], Value::UInt(3));
    assert_eq!(row[7], Value::UInt(4));
    assert_eq!(row[8], Value::Str("east".to_string()));
    assert_eq!(row[9], Value::Str("south".to_string()));
    assert_eq!(r.schema[0].dtype.name(), "UInt64");
    assert_eq!(r.schema[1].dtype.name(), "UInt64");
    assert_eq!(r.schema[2].dtype.name(), "Float64");
    assert_eq!(r.schema[3].dtype.name(), "UInt32");
    assert_eq!(r.schema[8].dtype.name(), "String");
}

#[test]
fn aggregates_with_expressions_and_float_sums() {
    let mut db = sales_db();
    let r = q(
        &mut db,
        "SELECT sum(amount * qty) AS revenue, max(amount + qty) AS m, sum(amount * 1.5) AS fsum, \
         avg(qty) AS aq FROM sales",
    );
    assert_eq!(r.rows[0][0], Value::UInt(379));
    assert_eq!(r.rows[0][1], Value::UInt(44));
    assert_eq!(r.rows[0][2], Value::Float(190.5));
    assert_eq!(r.schema[2].dtype.name(), "Float64");
    match r.rows[0][3] {
        Value::Float(f) => assert!((f - 23.0 / 7.0).abs() < 1e-12),
        ref other => panic!("avg type {:?}", other),
    }
}

#[test]
fn min_max_on_strings() {
    let mut db = sales_db();
    let r = q(&mut db, "SELECT min(product) AS mn, max(product) AS mx, anyLast(product) AS last FROM sales");
    assert_rows(&r, &[&["apple", "plum", "plum"]]);
}

#[test]
fn group_by_region_with_order_and_limit() {
    let mut db = sales_db();
    let r = q(
        &mut db,
        "SELECT region, count() AS c, sum(amount) AS total FROM sales GROUP BY region ORDER BY total DESC",
    );
    assert_eq!(r.column_names(), vec!["region", "c", "total"]);
    assert_rows(
        &r,
        &[
            &["west", "2", "70"],
            &["east", "2", "30"],
            &["north", "2", "20"],
            &["south", "1", "7"],
        ],
    );
    let r = q(
        &mut db,
        "SELECT region, sum(amount) AS total FROM sales GROUP BY region ORDER BY total DESC LIMIT 2",
    );
    assert_rows(&r, &[&["west", "70"], &["east", "30"]]);
}

#[test]
fn group_by_multiple_keys_and_ties() {
    let mut db = sales_db();
    let r = q(
        &mut db,
        "SELECT region, product, count() AS c, sum(amount) AS total FROM sales \
         GROUP BY region, product ORDER BY total DESC, region ASC",
    );
    assert_rows(
        &r,
        &[
            &["west", "apple", "2", "70"],
            &["east", "pear", "1", "20"],
            &["north", "apple", "1", "15"],
            &["east", "apple", "1", "10"],
            &["south", "plum", "1", "7"],
            &["north", "pear", "1", "5"],
        ],
    );
}

#[test]
fn group_by_alias_and_expression() {
    let mut db = sales_db();
    // Alias in GROUP BY expands to the select expression.
    let r = q(
        &mut db,
        "SELECT amount % 2 AS odd, count() AS c FROM sales GROUP BY odd ORDER BY odd",
    );
    assert_rows(&r, &[&["0", "4"], &["1", "3"]]);

    // Same expression written explicitly in GROUP BY.
    let r = q(
        &mut db,
        "SELECT amount % 2 AS odd, count() AS c FROM sales GROUP BY amount % 2 ORDER BY odd",
    );
    assert_rows(&r, &[&["0", "4"], &["1", "3"]]);

    // Expression referencing a grouped column.
    let r = q(
        &mut db,
        "SELECT region, sum(amount) + 1 AS boosted FROM sales GROUP BY region ORDER BY region",
    );
    assert_rows(
        &r,
        &[
            &["east", "31"],
            &["north", "21"],
            &["south", "8"],
            &["west", "71"],
        ],
    );
}

#[test]
fn group_by_without_aggregates_deduplicates() {
    let mut db = sales_db();
    let r = q(&mut db, "SELECT region FROM sales GROUP BY region ORDER BY region");
    assert_rows(&r, &[&["east"], &["north"], &["south"], &["west"]]);
    assert_eq!(r.schema[0].dtype.name(), "String");
}

#[test]
fn having_filters_groups() {
    let mut db = sales_db();
    let r = q(
        &mut db,
        "SELECT region, sum(amount) AS total FROM sales GROUP BY region HAVING total >= 20 ORDER BY total DESC",
    );
    assert_rows(&r, &[&["west", "70"], &["east", "30"], &["north", "20"]]);

    let r = q(
        &mut db,
        "SELECT region, count() AS c FROM sales GROUP BY region HAVING count() > 1 AND region != 'west' ORDER BY region",
    );
    assert_rows(&r, &[&["east", "2"], &["north", "2"]]);

    // HAVING without GROUP BY on an aggregate query.
    let r = q(&mut db, "SELECT count() AS c FROM sales HAVING count() > 100");
    assert_eq!(r.num_rows(), 0);
    let r = q(&mut db, "SELECT count() AS c FROM sales HAVING count() > 5");
    assert_rows(&r, &[&["7"]]);

    // HAVING on a non-aggregate query acts as a row filter.
    let r = q(&mut db, "SELECT region FROM sales HAVING amount > 35");
    assert_rows(&r, &[&["west"]]);
}

#[test]
fn order_by_aggregate_not_in_select() {
    let mut db = sales_db();
    let r = q(
        &mut db,
        "SELECT region FROM sales GROUP BY region ORDER BY count() DESC, region ASC LIMIT 2",
    );
    assert_rows(&r, &[&["east"], &["north"]]);
}

#[test]
fn empty_input_aggregates() {
    let mut db = sales_db();
    let r = q(
        &mut db,
        "SELECT count() AS c, sum(amount) AS s, avg(amount) AS a, min(amount) AS mn, max(amount) AS mx, \
         uniq(region) AS u, sum(amount * 1.0) AS fs FROM sales WHERE amount > 1000",
    );
    assert_eq!(r.rows[0][0], Value::UInt(0));
    assert_eq!(r.rows[0][1], Value::UInt(0));
    assert!(matches!(r.rows[0][2], Value::Float(f) if f.is_nan()));
    assert_eq!(r.rows[0][3], Value::UInt(0));
    assert_eq!(r.rows[0][4], Value::UInt(0));
    assert_eq!(r.rows[0][5], Value::UInt(0));
    assert_eq!(r.rows[0][6], Value::Float(0.0));
    // Default for String min/max is the empty string.
    let r = q(&mut db, "SELECT min(region) AS mn, max(region) AS mx FROM sales WHERE 0");
    assert_rows(&r, &[&["", ""]]);

    // With GROUP BY an empty input yields zero groups.
    let r = q(&mut db, "SELECT region, count() AS c FROM sales WHERE 0 GROUP BY region");
    assert_eq!(r.num_rows(), 0);
    assert_eq!(r.column_names(), vec!["region", "c"]);
    assert_eq!(r.schema[1].dtype.name(), "UInt64");
}

#[test]
fn join_aggregation_query() {
    let mut db = sales_db();
    db.execute("CREATE TABLE products (product String, price Float64, category String) ENGINE = Memory")
        .unwrap();
    db.execute(
        "INSERT INTO products VALUES ('apple', 1.5, 'fruit'), ('pear', 2.0, 'fruit'), ('plum', 3.0, 'fruit'), ('kiwi', 4.0, 'other')",
    )
    .unwrap();
    // kiwi has no sales rows; every sales row matches one product.
    let r = q(
        &mut db,
        "SELECT p.category AS category, count() AS sales_rows, sum(s.qty) AS units, round(sum(s.amount * p.price), 2) AS revenue \
         FROM sales AS s INNER JOIN products AS p ON s.product = p.product \
         GROUP BY p.category ORDER BY revenue DESC",
    );
    assert_eq!(r.column_names(), vec!["category", "sales_rows", "units", "revenue"]);
    // amounts: apple 10+30+40+15=95 *1.5=142.5; pear (20+5)*2=50; plum 7*3=21; total 213.5
    assert_rows(&r, &[&["fruit", "7", "23", "213.5"]]);

    let r = q(
        &mut db,
        "SELECT p.product AS product, count() AS c, sum(s.amount) AS total \
         FROM sales AS s JOIN products AS p ON s.product = p.product \
         GROUP BY p.product ORDER BY total DESC",
    );
    assert_rows(
        &r,
        &[&["apple", "4", "95"], &["pear", "2", "25"], &["plum", "1", "7"]],
    );
}

#[test]
fn join_where_qualified_star_and_on_residual() {
    let mut db = Database::new();
    db.execute("CREATE TABLE a (id UInt32, v UInt8, tag String) ENGINE = Memory")
        .unwrap();
    db.execute("CREATE TABLE b (id UInt32, name String) ENGINE = Memory")
        .unwrap();
    db.execute("INSERT INTO a VALUES (1, 10, 'x'), (2, 20, 'y'), (3, 5, 'z'), (4, 40, 'w')")
        .unwrap();
    db.execute("INSERT INTO b VALUES (2, 'two'), (3, 'three'), (4, 'four'), (9, 'nine')")
        .unwrap();

    // WHERE after the join, qualified star for the right side.
    let r = q(
        &mut db,
        "SELECT b.* FROM a INNER JOIN b ON a.id = b.id WHERE a.v >= 20 ORDER BY b.id",
    );
    assert_eq!(r.column_names(), vec!["id", "name"]);
    assert_rows(&r, &[&["2", "two"], &["4", "four"]]);

    // Non-equi conjuncts in ON become residual filters on joined rows.
    let r = q(
        &mut db,
        "SELECT a.id AS id FROM a JOIN b ON a.id = b.id AND a.v > 10 ORDER BY id",
    );
    assert_rows(&r, &[&["2"], &["4"]]);

    // ON condition referencing only the left side is a residual filter too.
    let r = q(
        &mut db,
        "SELECT b.name AS name FROM a JOIN b ON a.id = b.id AND a.v = 5",
    );
    assert_rows(&r, &[&["three"]]);
}

#[test]
fn join_key_expression_and_mixed_integer_widths() {
    let mut db = Database::new();
    db.execute("CREATE TABLE small (id UInt8, name String) ENGINE = Memory")
        .unwrap();
    db.execute("CREATE TABLE big (id UInt32, val Int16) ENGINE = Memory")
        .unwrap();
    db.execute("INSERT INTO small VALUES (1, 'one'), (2, 'two'), (3, 'three')")
        .unwrap();
    db.execute("INSERT INTO big VALUES (2, -5), (3, 7), (4, 9)")
        .unwrap();

    let r = q(
        &mut db,
        "SELECT s.name AS name, b.val AS val FROM small AS s JOIN big AS b ON b.id = s.id + 1 ORDER BY b.id",
    );
    assert_rows(&r, &[&["one", "-5"], &["two", "7"], &["three", "9"]]);

    // Int8 vs UInt8 keys unify through the common numeric type.
    db.execute("CREATE TABLE neg (id Int8) ENGINE = Memory").unwrap();
    db.execute("INSERT INTO neg VALUES (-1), (2)").unwrap();
    let r = q(
        &mut db,
        "SELECT small.name AS name FROM small JOIN neg ON small.id = neg.id ORDER BY name",
    );
    assert_rows(&r, &[&["two"]]);
}

#[test]
fn self_join_with_aliases() {
    let mut db = Database::new();
    db.execute("CREATE TABLE chain (id UInt32, parent UInt32) ENGINE = Memory")
        .unwrap();
    db.execute("INSERT INTO chain VALUES (1, 0), (2, 1), (3, 2), (4, 2)")
        .unwrap();
    let r = q(
        &mut db,
        "SELECT c.id AS child, p.id AS parent FROM chain AS c JOIN chain AS p ON c.parent = p.id ORDER BY child",
    );
    assert_rows(&r, &[&["2", "1"], &["3", "2"], &["4", "2"]]);
}

#[test]
fn join_errors() {
    let mut db = Database::new();
    db.execute("CREATE TABLE a (id UInt32) ENGINE = Memory").unwrap();
    db.execute("CREATE TABLE b (id String) ENGINE = Memory").unwrap();
    db.execute("INSERT INTO a VALUES (1)").unwrap();
    db.execute("INSERT INTO b VALUES ('x')").unwrap();

    assert_err(
        &mut db,
        "SELECT * FROM a LEFT JOIN a AS a2 ON a.id = a2.id",
        "LEFT JOIN is not supported",
    );
    assert_err(
        &mut db,
        "SELECT * FROM a JOIN b ON a.id = b.id",
        "incompatible types",
    );
    assert_err(
        &mut db,
        "SELECT * FROM a JOIN a AS a2 ON a.id > a2.id",
        "hash join only",
    );
    assert_err(
        &mut db,
        "SELECT id FROM a JOIN a AS a2 ON a.id = a2.id",
        "Ambiguous identifier 'id'",
    );
    assert_err(
        &mut db,
        "SELECT * FROM a JOIN a ON a.id = a.id",
        "used more than once",
    );
    assert_err(
        &mut db,
        "SELECT * FROM a, b",
        "implicit CROSS JOIN",
    );
    assert_err(
        &mut db,
        "SELECT * FROM a JOIN a AS a2 ON a.id = a2.id JOIN a AS a3 ON a.id = a3.id",
        "Multiple JOINs are not supported",
    );
    assert_err(
        &mut db,
        "SELECT * FROM a JOIN (SELECT 1) AS x ON 1 = 1",
        "Expected table name",
    );
    assert_err(&mut db, "SELECT * FROM a JOIN b", "Expected ON");
}

#[test]
fn join_with_distinct_and_order_by_output() {
    let mut db = Database::new();
    db.execute("CREATE TABLE l (k UInt8, g String) ENGINE = Memory").unwrap();
    db.execute("CREATE TABLE r (k UInt8, h String) ENGINE = Memory").unwrap();
    db.execute("INSERT INTO l VALUES (1, 'a'), (2, 'a'), (3, 'b')").unwrap();
    db.execute("INSERT INTO r VALUES (1, 'x'), (1, 'y'), (2, 'x')").unwrap();
    let r = q(
        &mut db,
        "SELECT DISTINCT l.g AS g, r.h AS h FROM l JOIN r ON l.k = r.k ORDER BY g, h",
    );
    // l row (3, 'b') has no matching right row, so only 'a' pairs survive;
    // duplicate (a, x) pairs are removed by DISTINCT.
    assert_rows(&r, &[&["a", "x"], &["a", "y"]]);
}

#[test]
fn multi_block_execution_is_stable() {
    let sqls = [
        "SELECT region, count() AS c, sum(amount) AS total FROM sales GROUP BY region ORDER BY total DESC",
        "SELECT product, count() AS c FROM sales GROUP BY product HAVING c >= 2 ORDER BY product",
        "SELECT amount % 2 AS odd, count() AS c FROM sales GROUP BY odd ORDER BY odd",
        "SELECT region, sum(amount) AS total FROM sales GROUP BY region ORDER BY total DESC LIMIT 2 OFFSET 1",
        "SELECT count() AS c, sum(amount) AS s, min(amount) AS mn FROM sales",
        "SELECT region, product, amount FROM sales ORDER BY amount DESC, region ASC",
    ];
    let mut small = sales_db();
    small.max_block_size = 2; // 7 rows -> 4 scan blocks
    let mut tiny = sales_db();
    tiny.max_block_size = 1;
    let mut large = sales_db();
    for sql in sqls {
        let expected = cells(&q(&mut large, sql));
        assert_eq!(cells(&q(&mut small, sql)), expected, "max_block_size=2: {}", sql);
        assert_eq!(cells(&q(&mut tiny, sql)), expected, "max_block_size=1: {}", sql);
    }
    // Aggregates remain the same even when a group spans several blocks.
    let r = q(&mut small, "SELECT count() AS c, sum(amount) AS s FROM sales");
    assert_eq!(r.rows[0][0], Value::UInt(7));
    assert_eq!(r.rows[0][1], Value::UInt(127));
}

#[test]
fn group_by_on_join_multi_block() {
    let mut db = sales_db();
    db.max_block_size = 2;
    db.execute("CREATE TABLE p2 (product String, price Float64) ENGINE = Memory")
        .unwrap();
    db.execute("INSERT INTO p2 VALUES ('apple', 1.5), ('pear', 2.0), ('plum', 3.0)")
        .unwrap();
    let r = q(
        &mut db,
        "SELECT p2.product AS product, count() AS c, round(sum(s.amount * p2.price), 1) AS revenue \
         FROM sales AS s JOIN p2 ON s.product = p2.product GROUP BY p2.product ORDER BY revenue DESC",
    );
    assert_rows(&r, &[&["apple", "4", "142.5"], &["pear", "2", "50"], &["plum", "1", "21"]]);
}
