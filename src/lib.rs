//! # ClickHouseRT
//!
//! A from-scratch columnar OLAP database subset modelled on ClickHouse,
//! written in Rattle's Rust dialect. The crate mirrors ClickHouse's core
//! architecture in miniature:
//!
//! - **SQL front end** ([`sql`]): lexer, AST and recursive-descent parser for
//!   CREATE/DROP TABLE, INSERT (VALUES or SELECT), SELECT (WHERE, GROUP BY,
//!   HAVING, ORDER BY, LIMIT, DISTINCT, INNER JOIN), EXPLAIN, SHOW TABLES,
//!   DESCRIBE and OPTIMIZE TABLE.
//! - **Vectorised execution** ([`eval`], [`functions`], [`aggregate`]):
//!   expressions are evaluated block-at-a-time over typed [`column::Column`]
//!   arrays; aggregation uses hash tables over group keys.
//! - **Storage engines** ([`storage`]): `Memory` and a `MergeTree`-style
//!   engine with immutable sorted parts, a sparse primary-key index, per-part
//!   min/max statistics, synchronous merges, and scan planning that prunes
//!   parts, granules and columns.
//! - **Planner/executor** ([`exec`]): predicate pushdown into scan pruning,
//!   hash join, hash aggregation, sorting and EXPLAIN output.
//!
//! Sources are plain `.rs` files (Rattle's Rust dialect), so the same crate is
//! checked with `cargo` on any platform and can be built by the Rattle
//! toolchain on x86-64 Linux (see `BUILD.bazel`).

#![forbid(unsafe_code)]

pub mod aggregate;
pub mod block;
pub mod column;
pub mod error;
pub mod eval;
pub mod exec;
pub mod format;
pub mod functions;
pub mod result;
pub mod sql;
pub mod storage;
pub mod types;

pub use error::{DbError, Result};
pub use result::{QueryResult, QueryStats, StatementResult};
pub use storage::DEFAULT_MAX_BLOCK_SIZE;

use std::collections::BTreeMap;

use crate::sql::{parse_statements, parse_statement};
use crate::storage::Table;

/// Resolves `[default.]name` into a catalog key. Only the `default` database
/// exists (like a single-node ClickHouse server with the default database).
pub fn resolve_table_name(name: &str) -> Result<String> {
    if let Some((db, table)) = name.split_once('.') {
        if table.is_empty() || table.contains('.') {
            return Err(DbError::new(format!("Invalid table name '{}'", name)));
        }
        if db.eq_ignore_ascii_case("default") {
            Ok(table.to_string())
        } else {
            Err(DbError::new(format!(
                "Database '{}' doesn't exist (only the 'default' database is available)",
                db
            )))
        }
    } else if name.is_empty() {
        Err(DbError::new("Empty table name"))
    } else {
        Ok(name.to_string())
    }
}

/// A single-node database: a catalog of tables plus the SQL entry points.
#[derive(Clone, Debug)]
pub struct Database {
    name: String,
    tables: BTreeMap<String, Table>,
    /// Block size used while scanning (ClickHouse's `max_block_size`).
    pub max_block_size: usize,
}

impl Default for Database {
    fn default() -> Self {
        Database::new()
    }
}

impl Database {
    pub fn new() -> Database {
        Database {
            name: "default".to_string(),
            tables: BTreeMap::new(),
            max_block_size: DEFAULT_MAX_BLOCK_SIZE,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.get(name)
    }

    pub fn table_mut(&mut self, name: &str) -> Option<&mut Table> {
        self.tables.get_mut(name)
    }

    pub fn table_names(&self) -> Vec<String> {
        self.tables.keys().cloned().collect()
    }

    pub(crate) fn add_table(&mut self, table: Table) {
        self.tables.insert(table.name.clone(), table);
    }

    pub(crate) fn remove_table(&mut self, name: &str) {
        self.tables.remove(name);
    }

    /// Executes exactly one SQL statement.
    pub fn execute(&mut self, sql: &str) -> Result<StatementResult> {
        let stmt = parse_statement(sql)?;
        exec::execute_statement(self, stmt)
    }

    /// Executes a semicolon-separated SQL script in order, stopping at the
    /// first error.
    pub fn execute_script(&mut self, sql: &str) -> Result<Vec<StatementResult>> {
        let stmts = parse_statements(sql)?;
        let mut out = Vec::with_capacity(stmts.len());
        for stmt in stmts {
            out.push(exec::execute_statement(self, stmt)?);
        }
        Ok(out)
    }

    /// Convenience for queries: executes `sql` and requires a result set.
    pub fn query(&mut self, sql: &str) -> Result<QueryResult> {
        match self.execute(sql)? {
            StatementResult::Query(q) => Ok(q),
            _ => Err(DbError::new(
                "Statement did not return a result set (expected SELECT / SHOW / DESCRIBE / EXPLAIN)",
            )),
        }
    }
}
