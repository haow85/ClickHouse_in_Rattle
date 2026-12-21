//! Storage engine tests: Memory blocks, MergeTree parts, sparse index,
//! min/max pruning, merges, OPTIMIZE and column pruning.

use clickhouse_rt::storage::{ColumnBound, Engine, ScanHints, Table};
use clickhouse_rt::types::{DataType, Value};
use clickhouse_rt::{Database, StatementResult};

fn make_events_db() -> Database {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE events (ts UInt32, level UInt8, msg String) \
         ENGINE = MergeTree() ORDER BY ts \
         SETTINGS index_granularity = 4, max_parts_before_merge = 100",
    )
    .unwrap();
    // Four parts of 10 rows each. Part b has ts in [10*b, 10*b+10) and a
    // constant level b, so min/max stats differ per part.
    for b in 0..4u32 {
        let mut sql = String::from("INSERT INTO events VALUES ");
        for r in 0..10u32 {
            let ts = b * 10 + r;
            if r > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("({}, {}, 'm{}')", ts, b, ts));
        }
        db.execute(&sql).unwrap();
    }
    db
}

fn hint(col: &str, lower: Option<(Value, bool)>, upper: Option<(Value, bool)>) -> ScanHints {
    ScanHints {
        bounds: vec![ColumnBound {
            column: col.to_string(),
            lower,
            upper,
        }],
    }
}

fn mt<'a>(db: &'a Database, name: &str) -> &'a clickhouse_rt::storage::mergetree::MergeTreeStore {
    match &db.table(name).unwrap().engine {
        Engine::MergeTree(m) => m,
        _ => panic!("expected MergeTree"),
    }
}

#[test]
fn memory_engine_appends_blocks_and_scans_all() {
    let mut db = Database::new();
    db.execute("CREATE TABLE m (a UInt8, b String) ENGINE = Memory").unwrap();
    db.execute("INSERT INTO m VALUES (1, 'x'), (2, 'y')").unwrap();
    db.execute("INSERT INTO m VALUES (3, 'z')").unwrap();
    let t = db.table("m").unwrap();
    let parts = t.part_summaries();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].name, "block_1");
    assert_eq!(parts[0].rows, 2);
    assert_eq!(parts[1].name, "block_2");
    assert_eq!(parts[1].rows, 1);
    assert_eq!(t.row_count(), 3);

    let task = t.plan_scan(&["b".to_string()], &ScanHints::default()).unwrap();
    assert_eq!(task.stats.read_rows, 3);
    assert_eq!(task.stats.total_rows, 3);
    assert_eq!(task.stats.selected_parts, 2);
    let blocks = t.read_scan(&task, 100).unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].names, vec!["b"]);
    assert_eq!(blocks[0].num_rows, 2);
    assert_eq!(blocks[0].columns[0].get(0), Value::Str("x".into()));
    assert_eq!(blocks[1].columns[0].get(0), Value::Str("z".into()));

    // Memory has no parts to merge.
    match db.execute("OPTIMIZE TABLE m FINAL").unwrap() {
        StatementResult::Optimize { outcome, .. } => {
            assert!(!outcome.merged);
            assert_eq!(outcome.parts_before, 2);
        }
        _ => panic!("expected Optimize"),
    }
}

#[test]
fn mergetree_sorts_part_and_builds_sparse_index() {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE mt (k UInt32, v String) ENGINE = MergeTree ORDER BY k \
         SETTINGS index_granularity = 2, max_parts_before_merge = 10",
    )
    .unwrap();
    db.execute("INSERT INTO mt VALUES (5, 'e'), (1, 'a'), (4, 'd'), (2, 'b'), (3, 'c')")
        .unwrap();
    let store = mt(&db, "mt");
    assert_eq!(store.parts.len(), 1);
    let part = &store.parts[0];
    assert_eq!(part.name, "all_1_1_0");
    assert_eq!(part.rows, 5);
    assert_eq!(part.level, 0);
    let keys: Vec<Value> = (0..5).map(|r| part.columns[0].get(r)).collect();
    assert_eq!(
        keys,
        vec![
            Value::UInt(1),
            Value::UInt(2),
            Value::UInt(3),
            Value::UInt(4),
            Value::UInt(5)
        ]
    );
    let vals: Vec<Value> = (0..5).map(|r| part.columns[1].get(r)).collect();
    assert_eq!(
        vals,
        vec![
            Value::Str("a".into()),
            Value::Str("b".into()),
            Value::Str("c".into()),
            Value::Str("d".into()),
            Value::Str("e".into())
        ]
    );
    // Granules of 2 rows: marks are the first key of each granule.
    assert_eq!(part.offsets, vec![0, 2, 4]);
    assert_eq!(
        part.marks,
        vec![vec![Value::UInt(1)], vec![Value::UInt(3)], vec![Value::UInt(5)]]
    );
    assert_eq!(part.minmax[0], (Value::UInt(1), Value::UInt(5)));
    assert_eq!(
        part.minmax[1],
        (Value::Str("a".into()), Value::Str("e".into()))
    );
}

#[test]
fn mergetree_multi_column_order_by() {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE mt (a UInt8, b UInt8, name String) ENGINE = MergeTree ORDER BY (a, b) \
         SETTINGS index_granularity = 2, max_parts_before_merge = 10",
    )
    .unwrap();
    db.execute(
        "INSERT INTO mt VALUES (2, 1, 'x'), (1, 2, 'y'), (1, 1, 'z'), (2, 0, 'w'), (1, 3, 'v')",
    )
    .unwrap();
    let store = mt(&db, "mt");
    let part = &store.parts[0];
    let rows: Vec<(Value, Value, Value)> = (0..5)
        .map(|r| (part.columns[0].get(r), part.columns[1].get(r), part.columns[2].get(r)))
        .collect();
    assert_eq!(
        rows,
        vec![
            (Value::UInt(1), Value::UInt(1), Value::Str("z".into())),
            (Value::UInt(1), Value::UInt(2), Value::Str("y".into())),
            (Value::UInt(1), Value::UInt(3), Value::Str("v".into())),
            (Value::UInt(2), Value::UInt(0), Value::Str("w".into())),
            (Value::UInt(2), Value::UInt(1), Value::Str("x".into())),
        ]
    );
    // Marks hold the full ORDER BY key tuple.
    assert_eq!(
        part.marks,
        vec![
            vec![Value::UInt(1), Value::UInt(1)],
            vec![Value::UInt(1), Value::UInt(3)],
            vec![Value::UInt(2), Value::UInt(1)]
        ]
    );
}

#[test]
fn mergetree_auto_merge_when_parts_exceed_threshold() {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE mt (k UInt32) ENGINE = MergeTree ORDER BY k \
         SETTINGS index_granularity = 2, max_parts_before_merge = 2",
    )
    .unwrap();
    db.execute("INSERT INTO mt VALUES (5), (1)").unwrap();
    db.execute("INSERT INTO mt VALUES (4), (2)").unwrap();
    {
        let store = mt(&db, "mt");
        assert_eq!(store.parts.len(), 2);
        assert_eq!(store.merges, 0);
        assert_eq!(store.parts.len(), store.parts.iter().len());
    }
    // Third insert: 3 parts > 2 -> all merged into one level-1 part.
    db.execute("INSERT INTO mt VALUES (3)").unwrap();
    {
        let store = mt(&db, "mt");
        assert_eq!(store.parts.len(), 1);
        assert_eq!(store.merges, 1);
        assert_eq!(store.parts_written, 3);
        let part = &store.parts[0];
        assert_eq!(part.name, "all_1_3_1");
        assert_eq!(part.level, 1);
        assert_eq!(part.rows, 5);
        let keys: Vec<Value> = (0..5).map(|r| part.columns[0].get(r)).collect();
        assert_eq!(
            keys,
            vec![
                Value::UInt(1),
                Value::UInt(2),
                Value::UInt(3),
                Value::UInt(4),
                Value::UInt(5)
            ]
        );
        // Granules rebuilt for the merged part of 5 rows with granularity 2.
        assert_eq!(part.offsets, vec![0, 2, 4]);
        assert_eq!(
            part.marks,
            vec![vec![Value::UInt(1)], vec![Value::UInt(3)], vec![Value::UInt(5)]]
        );
    }
    let r = db.query("SELECT count() AS c, sum(k) AS s, min(k) AS mn, max(k) AS mx FROM mt").unwrap();
    assert_eq!(r.rows[0][0], Value::UInt(5));
    assert_eq!(r.rows[0][1], Value::UInt(15));
    assert_eq!(r.rows[0][2], Value::UInt(1));
    assert_eq!(r.rows[0][3], Value::UInt(5));

    // A fourth insert adds a standalone part again.
    db.execute("INSERT INTO mt VALUES (6)").unwrap();
    assert_eq!(mt(&db, "mt").parts.len(), 2);
}

#[test]
fn optimize_final_merges_all_parts() {
    let mut db = make_events_db();
    assert_eq!(mt(&db, "events").parts.len(), 4);
    let outcome = match db.execute("OPTIMIZE TABLE events FINAL").unwrap() {
        StatementResult::Optimize { outcome, .. } => outcome,
        _ => panic!("expected Optimize"),
    };
    assert_eq!(outcome.parts_before, 4);
    assert_eq!(outcome.parts_after, 1);
    assert_eq!(outcome.rows, 40);
    assert!(outcome.merged);
    {
        let store = mt(&db, "events");
        assert_eq!(store.parts.len(), 1);
        assert_eq!(store.merges, 1);
        let part = &store.parts[0];
        assert_eq!(part.name, "all_1_4_1");
        assert_eq!(part.level, 1);
        assert_eq!(part.rows, 40);
        assert_eq!(part.offsets.len(), 10); // 40 rows / granularity 4
        let ts: Vec<u32> = (0..40)
            .map(|r| match part.columns[0].get(r) {
                Value::UInt(x) => x as u32,
                other => panic!("unexpected {:?}", other),
            })
            .collect();
        assert_eq!(ts, (0..40u32).collect::<Vec<u32>>());
    }
    // Second OPTIMIZE is a no-op.
    match db.execute("OPTIMIZE TABLE events FINAL").unwrap() {
        StatementResult::Optimize { outcome, .. } => {
            assert!(!outcome.merged);
            assert_eq!(outcome.parts_before, 1);
        }
        _ => panic!("expected Optimize"),
    }
    // Data intact after the merge.
    let r = db
        .query("SELECT count() AS c, sum(ts) AS s, uniq(level) AS lv FROM events")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::UInt(40));
    assert_eq!(r.rows[0][1], Value::UInt((0..40u64).sum::<u64>()));
    assert_eq!(r.rows[0][2], Value::UInt(4));
}

#[test]
fn order_by_tuple_keeps_insertion_order_without_granule_pruning() {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE tup (a UInt32) ENGINE = MergeTree ORDER BY tuple() SETTINGS index_granularity = 2",
    )
    .unwrap();
    db.execute("INSERT INTO tup VALUES (3), (1), (2)").unwrap();
    {
        let store = mt(&db, "tup");
        let part = &store.parts[0];
        let values: Vec<Value> = (0..3).map(|r| part.columns[0].get(r)).collect();
        assert_eq!(values, vec![Value::UInt(3), Value::UInt(1), Value::UInt(2)]);
        assert!(part.marks.iter().all(|m| m.is_empty()));
        assert_eq!(part.offsets, vec![0, 2]);
    }
    // A pk bound cannot prune granules for tuple(), but the filter still works.
    let t = db.table("tup").unwrap();
    let hints = hint("a", Some((Value::UInt(2), true)), None);
    let task = t.plan_scan(&["a".to_string()], &hints).unwrap();
    assert_eq!(task.chunks.len(), 1);
    assert_eq!(task.chunks[0].row_start, 0);
    assert_eq!(task.chunks[0].row_end, 3);
    let r = db.query("SELECT a FROM tup WHERE a >= 2 ORDER BY a").unwrap();
    assert_eq!(r.rows.len(), 2);
}

#[test]
fn pruning_parts_and_granules_by_primary_key_range() {
    let mut db = make_events_db();
    let t = db.table("events").unwrap();

    // ts >= 13 AND ts < 17: only part 1 [10, 19] survives min/max pruning.
    // marks of part 1: [10, 14, 18]; lower 13 -> start granule 0, upper 17 ->
    // end granule 2 -> 2 granules, 8 rows.
    let hints = hint(
        "ts",
        Some((Value::UInt(13), true)),
        Some((Value::UInt(17), false)),
    );
    let task = t.plan_scan(&["ts".to_string(), "msg".to_string()], &hints).unwrap();
    assert_eq!(task.columns, vec![0, 2]);
    assert_eq!(task.stats.total_parts, 4);
    assert_eq!(task.stats.selected_parts, 1);
    assert_eq!(task.stats.total_granules, 12);
    assert_eq!(task.stats.selected_granules, 2);
    assert_eq!(task.stats.read_rows, 8);
    assert_eq!(task.stats.total_rows, 40);
    assert_eq!(task.chunks.len(), 1);
    assert_eq!(task.chunks[0].source, 1);
    assert_eq!(task.chunks[0].row_start, 0);
    assert_eq!(task.chunks[0].row_end, 8);

    // ts = 25: part 2 selected; marks [20, 24, 28]; one granule [4, 8) covers it.
    let hints = hint("ts", Some((Value::UInt(25), true)), Some((Value::UInt(25), true)));
    let task = t.plan_scan(&["ts".to_string()], &hints).unwrap();
    assert_eq!(task.stats.selected_parts, 1);
    assert_eq!(task.stats.selected_granules, 1);
    assert_eq!(task.stats.read_rows, 4);
    assert_eq!(task.chunks[0].source, 2);
    assert_eq!(task.chunks[0].row_start, 4);
    assert_eq!(task.chunks[0].row_end, 8);

    // Lower bound only: ts > 35 -> part 3 selected; marks [30, 34, 38]:
    // first mark >= 35 is index 2 (38) -> start granule 1 (conservative: the
    // granule starting at 34 may contain 35..37). Rows [4, 10) -> 6 rows.
    let hints = hint("ts", Some((Value::UInt(35), false)), None);
    let task = t.plan_scan(&["ts".to_string()], &hints).unwrap();
    assert_eq!(task.stats.selected_parts, 1);
    assert_eq!(task.chunks[0].source, 3);
    assert_eq!(task.chunks[0].row_start, 4);
    assert_eq!(task.chunks[0].row_end, 10);
    assert_eq!(task.stats.read_rows, 6);

    // The executor still applies the full filter on the pruned scan.
    let r = db
        .query("SELECT ts FROM events WHERE ts > 35 ORDER BY ts")
        .unwrap();
    assert_eq!(r.rows.len(), 4); // 36, 37, 38, 39
    assert_eq!(r.stats.read_rows, 6);
    assert_eq!(r.stats.selected_parts, 1);
    assert_eq!(r.stats.total_parts, 4);
}

#[test]
fn pruning_with_bounds_on_any_column_and_strings() {
    let mut db = Database::new();
    db.execute(
        "CREATE TABLE kv (k String, grp UInt8, payload UInt64) ENGINE = MergeTree ORDER BY grp \
         SETTINGS index_granularity = 2, max_parts_before_merge = 100",
    )
    .unwrap();
    db.execute("INSERT INTO kv VALUES ('c', 1, 10), ('a', 1, 20)").unwrap();
    db.execute("INSERT INTO kv VALUES ('z', 2, 30), ('m', 2, 40)").unwrap();
    db.execute("INSERT INTO kv VALUES ('q', 3, 50), ('b', 3, 60)").unwrap();
    let t = db.table("kv").unwrap();

    // Non-leading column bound uses per-part min/max only.
    let hints = hint("grp", Some((Value::UInt(2), true)), Some((Value::UInt(2), true)));
    let task = t.plan_scan(&["k".to_string(), "payload".to_string()], &hints).unwrap();
    assert_eq!(task.stats.selected_parts, 1);
    assert_eq!(task.stats.selected_granules, 1);
    assert_eq!(task.stats.read_rows, 2);
    let blocks = t.read_scan(&task, 100).unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].names, vec!["k", "payload"]);

    // String min/max pruning on a non-key column.
    let hints = hint("k", Some((Value::Str("z".into()), true)), None);
    let task = t.plan_scan(&["k".to_string()], &hints).unwrap();
    assert_eq!(task.stats.selected_parts, 1);
    assert_eq!(task.chunks[0].source, 1);

    let r = db.query("SELECT k, payload FROM kv WHERE k >= 'z' AND grp = 2").unwrap();
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][0], Value::Str("z".into()));
    assert_eq!(r.rows[0][1], Value::UInt(30));
}

#[test]
fn pruning_contradictory_and_missing_bounds() {
    let db = make_events_db();
    let t = db.table("events").unwrap();

    // ts > 20 AND ts < 10: empty range -> nothing is read.
    let hints = hint(
        "ts",
        Some((Value::UInt(20), false)),
        Some((Value::UInt(10), false)),
    );
    let task = t.plan_scan(&["ts".to_string()], &hints).unwrap();
    assert!(task.chunks.is_empty());
    assert_eq!(task.stats.selected_parts, 0);
    assert_eq!(task.stats.selected_granules, 0);
    assert_eq!(task.stats.read_rows, 0);
    assert_eq!(task.stats.total_granules, 12);

    // Bounds for a column that is not in the table are ignored.
    let hints = hint("missing", Some((Value::UInt(1), true)), None);
    let task = t.plan_scan(&["ts".to_string()], &hints).unwrap();
    assert_eq!(task.stats.selected_parts, 4);
    assert_eq!(task.stats.read_rows, 40);
}

#[test]
fn read_scan_column_pruning_and_block_splitting() {
    let db = make_events_db();
    let t = db.table("events").unwrap();

    // Only `msg` is required: scan task reads a single column.
    let task = t.plan_scan(&["msg".to_string()], &ScanHints::default()).unwrap();
    assert_eq!(task.columns, vec![2]);
    let blocks = t.read_scan(&task, 7).unwrap();
    // 4 parts x 10 rows, chunks of 7 -> [7, 3] per part.
    assert_eq!(blocks.len(), 8);
    assert!(blocks.iter().all(|b| b.names == vec!["msg"]));
    let sizes: Vec<usize> = blocks.iter().map(|b| b.num_rows).collect();
    assert_eq!(sizes, vec![7, 3, 7, 3, 7, 3, 7, 3]);
    assert_eq!(blocks[0].columns[0].get(0), Value::Str("m0".into()));
    assert_eq!(blocks[1].columns[0].get(2), Value::Str("m9".into()));

    // No columns required (count()): blocks still carry row counts.
    let task = t.plan_scan(&[], &ScanHints::default()).unwrap();
    assert!(task.columns.is_empty());
    let blocks = t.read_scan(&task, 100).unwrap();
    assert_eq!(blocks.len(), 4);
    assert!(blocks.iter().all(|b| b.num_columns() == 0));
    assert_eq!(blocks.iter().map(|b| b.num_rows).sum::<usize>(), 40);

    // Unknown required column fails planning.
    assert!(t.plan_scan(&["nope".to_string()], &ScanHints::default()).is_err());
}

#[test]
fn mergetree_ddl_validation() {
    let mut db = Database::new();
    for (sql, needle) in [
        (
            "CREATE TABLE a (x UInt8) ENGINE = MergeTree ORDER BY nope",
            "Column 'nope' in ORDER BY does not exist",
        ),
        (
            "CREATE TABLE a (x UInt8) ENGINE = MergeTree ORDER BY (x, x)",
            "Duplicate column 'x' in ORDER BY",
        ),
        (
            "CREATE TABLE a (x UInt8) ENGINE = MergeTree ORDER BY x SETTINGS index_granularity = 0",
            "index_granularity must be >= 1",
        ),
        (
            "CREATE TABLE a (x UInt8) ENGINE = MergeTree ORDER BY x SETTINGS max_parts_before_merge = 0",
            "max_parts_before_merge must be >= 1",
        ),
        (
            "CREATE TABLE a (x UInt8) ENGINE = MergeTree ORDER BY x SETTINGS foo = 1",
            "Unknown MergeTree setting 'foo'",
        ),
        (
            "CREATE TABLE a (x UInt8) ENGINE = MergeTree ORDER BY (x + 1)",
            "ORDER BY expressions are not supported",
        ),
        (
            "CREATE TABLE a (x UInt8) ENGINE = MergeTree PARTITION BY x ORDER BY x",
            "Unsupported clause",
        ),
    ] {
        let err = db.execute(sql).expect_err(sql);
        assert!(
            err.message().contains(needle),
            "`{}` gave `{}`, expected `{}`",
            sql,
            err.message(),
            needle
        );
    }

    // Defaults: index_granularity 8192, max_parts_before_merge 4.
    db.execute("CREATE TABLE d (x UInt8) ENGINE = MergeTree ORDER BY x").unwrap();
    let store = mt(&db, "d");
    assert_eq!(store.index_granularity, 8192);
    assert_eq!(store.max_parts_before_merge, 4);

    // Settings are case-insensitive on the key, as in ClickHouse.
    db.execute(
        "CREATE TABLE c (x UInt8) ENGINE = MergeTree ORDER BY x SETTINGS INDEX_GRANULARITY = 3",
    )
    .unwrap();
    assert_eq!(mt(&db, "c").index_granularity, 3);
}

#[test]
fn table_create_validates_schema() {
    let mut db = Database::new();
    assert!(Table::create(
        "empty",
        vec![],
        &clickhouse_rt::sql::ast::EngineSpec {
            kind: clickhouse_rt::sql::ast::EngineKindAst::Memory,
            order_by: None,
            settings: vec![],
        }
    )
    .is_err());
    assert!(db.execute("CREATE TABLE x (a UInt8, a UInt8) ENGINE = Memory").is_err());
    assert!(db.execute("CREATE TABLE x (a UInt8) ENGINE = Memory SETTINGS index_granularity = 2").is_err());
    db.execute("CREATE TABLE x (a UInt8) ENGINE = Memory").unwrap();
    // schema method sanity
    assert_eq!(db.table("x").unwrap().column_names(), vec!["a"]);
    assert_eq!(db.table("x").unwrap().schema[0].dtype, DataType::UInt8);
}

#[test]
fn merge_rebuilds_index_and_prunes_after_optimize() {
    let mut db = make_events_db();
    let before = db
        .query("SELECT ts FROM events WHERE ts >= 13 AND ts < 17 ORDER BY ts")
        .unwrap();
    let before_rows: Vec<String> = before
        .rows
        .iter()
        .map(|r| r[0].to_plain_string())
        .collect();
    assert_eq!(before_rows, vec!["13", "14", "15", "16"]);
    let before_read = before.stats.read_rows;

    db.execute("OPTIMIZE TABLE events FINAL").unwrap();
    let after = db
        .query("SELECT ts FROM events WHERE ts >= 13 AND ts < 17 ORDER BY ts")
        .unwrap();
    let after_rows: Vec<String> = after
        .rows
        .iter()
        .map(|r| r[0].to_plain_string())
        .collect();
    assert_eq!(after_rows, before_rows);
    assert_eq!(after.stats.selected_parts, 1);
    assert_eq!(after.stats.total_parts, 1);
    // Sparse index of the merged part still prunes granules.
    assert!(after.stats.read_rows < after.stats.total_rows);
    assert!(after.stats.selected_granules < after.stats.total_granules);
    let _ = before_read;

    // EXPLAIN reflects the single merged part.
    let explain = db
        .query("EXPLAIN SELECT count() FROM events WHERE ts >= 13 AND ts < 17")
        .unwrap();
    let text: String = explain
        .rows
        .iter()
        .map(|r| r[0].to_plain_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("ReadFromMergeTree (events)"), "{}", text);
    assert!(text.contains("parts: 1 / 1 selected"), "{}", text);
    assert!(text.contains("predicate_bounds: events.ts >= 13 AND events.ts < 17"), "{}", text);
}

#[test]
fn explain_and_query_agree_on_pruning_stats() {
    let mut db = make_events_db();
    let explain = db
        .query("EXPLAIN SELECT sum(ts) AS s FROM events WHERE ts >= 13 AND ts < 17")
        .unwrap();
    let text: String = explain
        .rows
        .iter()
        .map(|r| r[0].to_plain_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("parts: 1 / 4 selected, granules: 2 / 12 selected, rows_to_read: 8 / 40"), "{}", text);
    assert!(text.contains("columns: ts"), "{}", text);
    assert!(!text.contains("msg"), "column pruning should omit msg: {}", text);

    let r = db
        .query("SELECT sum(ts) AS s FROM events WHERE ts >= 13 AND ts < 17")
        .unwrap();
    assert_eq!(r.stats.selected_parts, 1);
    assert_eq!(r.stats.total_parts, 4);
    assert_eq!(r.stats.selected_granules, 2);
    assert_eq!(r.stats.total_granules, 12);
    assert_eq!(r.stats.read_rows, 8);
    assert_eq!(r.rows[0][0], Value::UInt(13 + 14 + 15 + 16));
}
