//! Result types returned by the execution engine.

use crate::block::ColumnDef;
use crate::storage::{OptimizeOutcome, ScanStats};
use crate::types::Value;

/// Deterministic per-query counters (row/part/granule pruning statistics).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryStats {
    pub read_rows: u64,
    pub total_rows: u64,
    pub selected_parts: usize,
    pub total_parts: usize,
    pub selected_granules: usize,
    pub total_granules: usize,
}

impl QueryStats {
    pub fn from_scan(stats: &ScanStats) -> QueryStats {
        QueryStats {
            read_rows: stats.read_rows,
            total_rows: stats.total_rows,
            selected_parts: stats.selected_parts,
            total_parts: stats.total_parts,
            selected_granules: stats.selected_granules,
            total_granules: stats.total_granules,
        }
    }
}

/// Materialised result set of a SELECT / SHOW / DESCRIBE / EXPLAIN.
#[derive(Clone, Debug)]
pub struct QueryResult {
    pub schema: Vec<ColumnDef>,
    pub rows: Vec<Vec<Value>>,
    pub stats: QueryStats,
}

impl QueryResult {
    pub fn num_rows(&self) -> usize {
        self.rows.len()
    }

    pub fn column_names(&self) -> Vec<String> {
        self.schema.iter().map(|c| c.name.clone()).collect()
    }

    pub fn cell(&self, row: usize, col: usize) -> &Value {
        &self.rows[row][col]
    }
}

/// Outcome of executing one SQL statement.
#[derive(Clone, Debug)]
pub enum StatementResult {
    Query(QueryResult),
    Insert { table: String, rows: usize },
    CreateTable { table: String, created: bool },
    DropTable { table: String, existed: bool },
    Optimize { table: String, outcome: OptimizeOutcome },
}

impl StatementResult {
    pub fn as_query(&self) -> Option<&QueryResult> {
        match self {
            StatementResult::Query(q) => Some(q),
            _ => None,
        }
    }

    pub fn into_query(self) -> Option<QueryResult> {
        match self {
            StatementResult::Query(q) => Some(q),
            _ => None,
        }
    }
}
