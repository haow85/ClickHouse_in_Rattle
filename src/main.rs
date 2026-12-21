//! ClickHouseRT demo driver and tiny SQL shell.
//!
//! Usage:
//!   clickhouse-rt                 run the scripted showcase demo
//!   clickhouse-rt --repl          interactive SQL shell over the demo dataset
//!   clickhouse-rt --sql "<SQL>"   run one or more statements over the demo dataset
//!   clickhouse-rt --help

use std::io::{self, BufRead, Write};

use clickhouse_rt::format::format_pretty;
use clickhouse_rt::result::StatementResult;
use clickhouse_rt::{Database, Result};

const REGIONS: [&str; 4] = ["us-east", "us-west", "eu-central", "ap-south"];
const URLS: [&str; 6] = [
    "/index.html",
    "/search",
    "/product",
    "/cart",
    "/checkout",
    "/api/events",
];

// ----------------------------------------------------------------------
// Demo dataset
// ----------------------------------------------------------------------

fn hits_batch_sql(batch: usize) -> String {
    let mut sql = String::from(
        "INSERT INTO hits (event_time, user_id, region, url, status, bytes, duration) VALUES ",
    );
    for r in 0..30usize {
        let user_id = batch * 20 + (r % 20);
        let event_time = 1_700_000_000u64 + (batch as u64) * 3600 + ((r * 7) % 3600) as u64;
        let region = REGIONS[(user_id + batch) % REGIONS.len()];
        let url = URLS[(r + batch) % URLS.len()];
        let status = match r % 10 {
            7 => 404,
            8 => 500,
            9 => 301,
            _ => 200,
        };
        let bytes = 512u64 + (((r * 131 + batch * 37 + user_id * 13) % 4096) as u64) * 3;
        let duration = ((r * 53 + user_id * 17) % 400) as f64 / 10.0 + 5.0;
        if r > 0 {
            sql.push_str(", ");
        }
        sql.push_str(&format!(
            "({}, {}, '{}', '{}', {}, {}, {:.1})",
            event_time, user_id, region, url, status, bytes, duration
        ));
    }
    sql
}

fn users_insert_sql() -> String {
    let mut sql = String::from("INSERT INTO users (user_id, name, tier) VALUES ");
    for uid in 0..160usize {
        let tier = if uid % 10 == 0 {
            "enterprise"
        } else if uid % 3 == 0 {
            "pro"
        } else {
            "free"
        };
        if uid > 0 {
            sql.push_str(", ");
        }
        sql.push_str(&format!("({}, 'user_{:03}', '{}')", uid, uid, tier));
    }
    sql
}

fn load_demo(db: &mut Database) -> Result<()> {
    db.execute(
        "CREATE TABLE hits \
         (event_time UInt64, user_id UInt32, region String, url String, status UInt16, bytes UInt64, duration Float64) \
         ENGINE = MergeTree() \
         ORDER BY (user_id, event_time) \
         SETTINGS index_granularity = 8, max_parts_before_merge = 4",
    )?;
    db.execute(
        "CREATE TABLE users (user_id UInt32, name String, tier String) ENGINE = Memory",
    )?;
    for batch in 0..8 {
        db.execute(&hits_batch_sql(batch))?;
    }
    db.execute(&users_insert_sql())?;
    Ok(())
}

// ----------------------------------------------------------------------
// Output helpers
// ----------------------------------------------------------------------

fn print_parts(db: &Database, table: &str) {
    if let Some(t) = db.table(table) {
        let parts = t.part_summaries();
        let rendered: Vec<String> = parts
            .iter()
            .map(|p| format!("{}[{} rows, {} granules]", p.name, p.rows, p.granules))
            .collect();
        println!(
            "  parts of {} ({} active, {} rows): {}",
            table,
            parts.len(),
            t.row_count(),
            rendered.join(", ")
        );
    }
}

fn print_result(result: StatementResult, with_stats: bool) {
    match result {
        StatementResult::Query(q) => {
            let text = format_pretty(&q);
            if !text.is_empty() {
                println!("{}", text);
            }
            if with_stats {
                let s = &q.stats;
                if s.total_rows > 0 || s.read_rows > 0 || s.total_granules > 0 {
                    println!(
                        "{} row(s) in set  (read {}/{} rows, {}/{} parts, {}/{} granules)",
                        q.num_rows(),
                        s.read_rows,
                        s.total_rows,
                        s.selected_parts,
                        s.total_parts,
                        s.selected_granules,
                        s.total_granules
                    );
                } else {
                    println!("{} row(s) in set", q.num_rows());
                }
            }
        }
        StatementResult::Insert { table, rows } => {
            println!("OK: {} row(s) inserted into {}", rows, table);
        }
        StatementResult::CreateTable { table, created } => {
            println!(
                "OK: table {} {}",
                table,
                if created { "created" } else { "already exists" }
            );
        }
        StatementResult::DropTable { table, existed } => {
            println!(
                "OK: table {} {}",
                table,
                if existed { "dropped" } else { "did not exist" }
            );
        }
        StatementResult::Optimize { table, outcome } => {
            if outcome.merged {
                println!(
                    "OK: OPTIMIZE {} FINAL merged {} part(s) into {} ({} rows)",
                    table, outcome.parts_before, outcome.parts_after, outcome.rows
                );
            } else {
                println!(
                    "OK: OPTIMIZE {} FINAL: nothing to merge ({} part(s), {} rows)",
                    table, outcome.parts_after, outcome.rows
                );
            }
        }
    }
}

fn short_sql(sql: &str) -> String {
    let compact: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() > 150 {
        let head: String = compact.chars().take(147).collect();
        format!("{}...", head)
    } else {
        compact
    }
}

fn run_show(db: &mut Database, sql: &str) {
    println!("\nclickhouse-rt> {}", short_sql(sql));
    match db.execute(sql) {
        Ok(result) => print_result(result, true),
        Err(e) => println!("ERROR: {}", e),
    }
}

// ----------------------------------------------------------------------
// Scripted demo
// ----------------------------------------------------------------------

fn run_demo() {
    let mut db = Database::new();
    println!("ClickHouseRT — a ClickHouse subset written in Rattle's Rust dialect");
    println!("engines: Memory + MergeTree | vectorised execution | hash aggregation | hash join");
    if let Err(e) = load_demo(&mut db) {
        println!("demo setup failed: {}", e);
        return;
    }

    println!("\n=== 1. Catalog: SHOW TABLES / DESCRIBE ===");
    run_show(&mut db, "SHOW TABLES");
    run_show(&mut db, "DESCRIBE TABLE hits");

    println!("\n=== 2. MergeTree storage: parts, sparse index, merges ===");
    println!("240 rows loaded through 8 INSERT statements (30 rows each),");
    println!("index_granularity = 8, max_parts_before_merge = 4.");
    print_parts(&db, "hits");
    println!("  -> the 5th INSERT pushed the active part count above 4, so the first 5 parts");
    println!("     were merged synchronously into one level-1 part.");
    run_show(
        &mut db,
        "SELECT count() AS total_rows, uniq(user_id) AS distinct_users, uniq(region) AS regions, sum(bytes) AS total_bytes FROM hits",
    );
    run_show(
        &mut db,
        "SELECT * FROM hits WHERE user_id = 100 AND status = 200 ORDER BY event_time LIMIT 5",
    );

    println!("\n=== 3. Vectorised aggregation: WHERE / GROUP BY / HAVING / ORDER BY / LIMIT ===");
    run_show(
        &mut db,
        "SELECT region, count() AS requests, sum(bytes) AS total_bytes, round(avg(duration), 1) AS avg_ms \
         FROM hits WHERE status = 200 GROUP BY region ORDER BY total_bytes DESC LIMIT 3",
    );
    run_show(
        &mut db,
        "SELECT region, count() AS requests FROM hits GROUP BY region HAVING count() > 50 ORDER BY requests DESC",
    );

    println!("\n=== 4. Predicate pruning: part min/max statistics + sparse primary index ===");
    run_show(
        &mut db,
        "EXPLAIN SELECT count() AS rows, sum(bytes) AS total_bytes FROM hits WHERE user_id >= 100 AND user_id < 106",
    );
    run_show(
        &mut db,
        "SELECT count() AS rows, sum(bytes) AS total_bytes FROM hits WHERE user_id >= 100 AND user_id < 106",
    );
    run_show(
        &mut db,
        "SELECT count() AS rows, sum(bytes) AS total_bytes FROM hits WHERE user_id >= 140 AND user_id < 146",
    );

    println!("\n=== 5. INNER JOIN with a Memory table (hash join) ===");
    run_show(
        &mut db,
        "SELECT u.name AS user, u.tier AS tier, count() AS requests, sum(h.bytes) AS total_bytes \
         FROM hits AS h INNER JOIN users AS u ON h.user_id = u.user_id \
         WHERE h.status = 200 GROUP BY u.name, u.tier ORDER BY total_bytes DESC LIMIT 5",
    );

    println!("\n=== 6. INSERT ... SELECT and OPTIMIZE TABLE ... FINAL ===");
    run_show(
        &mut db,
        "CREATE TABLE region_totals (region String, requests UInt64, total_bytes UInt64) ENGINE = Memory",
    );
    run_show(
        &mut db,
        "INSERT INTO region_totals SELECT region, count(), sum(bytes) FROM hits GROUP BY region",
    );
    run_show(
        &mut db,
        "SELECT region, requests, total_bytes FROM region_totals ORDER BY total_bytes DESC",
    );
    print_parts(&db, "hits");
    run_show(&mut db, "OPTIMIZE TABLE hits FINAL");
    print_parts(&db, "hits");
    run_show(
        &mut db,
        "EXPLAIN SELECT count() AS rows, sum(bytes) AS total_bytes FROM hits WHERE user_id >= 100 AND user_id < 106",
    );

    println!("\nDemo finished. Run with --repl for an interactive SQL shell over this dataset.");
}

// ----------------------------------------------------------------------
// CLI entry points
// ----------------------------------------------------------------------

fn print_usage() {
    println!("ClickHouseRT — ClickHouse subset in Rattle's Rust dialect");
    println!();
    println!("Usage:");
    println!("  clickhouse-rt                  run the scripted demo");
    println!("  clickhouse-rt --repl           interactive SQL shell (demo dataset preloaded)");
    println!("  clickhouse-rt --sql \"<SQL>\"    execute SQL statement(s) (demo dataset preloaded)");
    println!("  clickhouse-rt --help           show this help");
}

fn run_sql_cli(sql: &str) {
    let mut db = Database::new();
    if let Err(e) = load_demo(&mut db) {
        eprintln!("demo setup failed: {}", e);
        return;
    }
    match db.execute_script(sql) {
        Ok(results) => {
            for result in results {
                print_result(result, true);
            }
        }
        Err(e) => eprintln!("ERROR: {}", e),
    }
}

fn run_repl() {
    let mut db = Database::new();
    if let Err(e) = load_demo(&mut db) {
        eprintln!("demo setup failed: {}", e);
        return;
    }
    println!("ClickHouseRT shell — demo tables `hits` and `users` are loaded.");
    println!("Enter one SQL statement per line ('exit' or 'quit' to leave).");
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    loop {
        print!("clickhouse-rt> ");
        let _ = stdout.flush();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("input error: {}", e);
                break;
            }
        }
        let sql = line.trim();
        if sql.is_empty() {
            continue;
        }
        if sql.eq_ignore_ascii_case("exit") || sql.eq_ignore_ascii_case("quit") || sql == "\\q" {
            break;
        }
        match db.execute(sql) {
            Ok(result) => print_result(result, true),
            Err(e) => println!("ERROR: {}", e),
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        run_demo();
        return;
    }
    match args[0].as_str() {
        "--help" | "-h" => print_usage(),
        "--repl" => run_repl(),
        "--sql" => {
            if args.len() < 2 {
                eprintln!("usage: clickhouse-rt --sql \"<SQL>\"");
                return;
            }
            run_sql_cli(&args[1..].join(" "));
        }
        other => {
            eprintln!("Unknown argument '{}'; try --help", other);
        }
    }
}
