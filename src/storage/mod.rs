//! Table storage engines: a simple in-memory `Memory` engine and a
//! `MergeTree`-style engine with immutable sorted parts, a sparse primary key
//! index, part min/max statistics and synchronous part merges.

pub mod memory;
pub mod mergetree;

use crate::block::{Block, ColumnDef};
use crate::column::Column;
use crate::error::{DbError, Result};
use crate::sql::ast::{EngineKindAst, EngineSpec};
use crate::types::Value;

/// Default block size used while scanning (ClickHouse's `max_block_size`).
pub const DEFAULT_MAX_BLOCK_SIZE: usize = 65536;

/// Predicate hints derived from `WHERE` for scan pruning. Only conjunctive
/// comparisons of the form `column <op> constant` contribute bounds.
#[derive(Clone, Debug, Default)]
pub struct ScanHints {
    pub bounds: Vec<ColumnBound>,
}

/// Inclusive/exclusive range bound on a table column.
#[derive(Clone, Debug)]
pub struct ColumnBound {
    /// Table-local column name.
    pub column: String,
    /// `(value, inclusive)` lower bound.
    pub lower: Option<(Value, bool)>,
    /// `(value, inclusive)` upper bound.
    pub upper: Option<(Value, bool)>,
}

/// A storage unit (Memory block or MergeTree part) plus the row range that a
/// scan must read from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanChunk {
    pub source: usize,
    pub row_start: usize,
    pub row_end: usize,
}

/// Statistics collected while planning a scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    pub read_rows: u64,
    pub total_rows: u64,
    pub selected_parts: usize,
    pub total_parts: usize,
    pub selected_granules: usize,
    pub total_granules: usize,
}

impl ScanStats {
    pub fn merge(&mut self, other: &ScanStats) {
        self.read_rows += other.read_rows;
        self.total_rows += other.total_rows;
        self.selected_parts += other.selected_parts;
        self.total_parts += other.total_parts;
        self.selected_granules += other.selected_granules;
        self.total_granules += other.total_granules;
    }
}

/// Result of planning a table scan: which columns to read, which row ranges
/// survive pruning, and what was pruned.
#[derive(Clone, Debug)]
pub struct ScanTask {
    /// Schema indices of the columns to read, in table schema order.
    pub columns: Vec<usize>,
    pub chunks: Vec<ScanChunk>,
    pub stats: ScanStats,
}

/// Human-readable view of one storage unit, used by demos and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartSummary {
    pub name: String,
    pub rows: usize,
    pub granules: usize,
}

/// Outcome of `OPTIMIZE TABLE t FINAL`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptimizeOutcome {
    pub parts_before: usize,
    pub parts_after: usize,
    pub rows: usize,
    pub merged: bool,
}

#[derive(Clone, Debug)]
pub enum Engine {
    Memory(memory::MemoryStore),
    MergeTree(mergetree::MergeTreeStore),
}

impl Engine {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Engine::Memory(_) => "Memory",
            Engine::MergeTree(_) => "MergeTree",
        }
    }

    /// Full-schema columns of a storage unit (block or part).
    pub fn source_columns(&self, source: usize) -> &[Column] {
        match self {
            Engine::Memory(m) => &m.blocks[source].columns,
            Engine::MergeTree(m) => &m.parts[source].columns,
        }
    }

    pub fn part_summaries(&self) -> Vec<PartSummary> {
        match self {
            Engine::Memory(m) => m.part_summaries(),
            Engine::MergeTree(m) => m.part_summaries(),
        }
    }
}

/// A table: schema plus a pluggable storage engine.
#[derive(Clone, Debug)]
pub struct Table {
    pub name: String,
    pub schema: Vec<ColumnDef>,
    pub engine: Engine,
}

impl Table {
    pub fn create(name: &str, columns: Vec<ColumnDef>, spec: &EngineSpec) -> Result<Table> {
        if columns.is_empty() {
            return Err(DbError::new("Table must have at least one column"));
        }
        for (i, col) in columns.iter().enumerate() {
            if col.name.starts_with("__chrt_") {
                return Err(DbError::new(format!(
                    "Column name '{}' uses the reserved prefix '__chrt_'",
                    col.name
                )));
            }
            if columns[..i].iter().any(|prev| prev.name == col.name) {
                return Err(DbError::new(format!(
                    "Duplicate column '{}' in table '{}'",
                    col.name, name
                )));
            }
        }
        let engine = match spec.kind {
            EngineKindAst::Memory => {
                if spec.order_by.is_some() {
                    return Err(DbError::new(
                        "ORDER BY is only supported for the MergeTree engine",
                    ));
                }
                if !spec.settings.is_empty() {
                    return Err(DbError::new(
                        "SETTINGS are only supported for the MergeTree engine",
                    ));
                }
                Engine::Memory(memory::MemoryStore::new())
            }
            EngineKindAst::MergeTree => {
                let order_cols = spec.order_by.as_ref().ok_or_else(|| {
                    DbError::new(format!(
                        "MergeTree engine for table '{}' requires an ORDER BY clause (use ORDER BY tuple() for no sorting key)",
                        name
                    ))
                })?;
                let mut order_idx: Vec<usize> = Vec::new();
                for col in order_cols {
                    let idx = columns
                        .iter()
                        .position(|c| &c.name == col)
                        .ok_or_else(|| {
                            DbError::new(format!(
                                "Column '{}' in ORDER BY does not exist in table '{}'",
                                col, name
                            ))
                        })?;
                    if order_idx.contains(&idx) {
                        return Err(DbError::new(format!(
                            "Duplicate column '{}' in ORDER BY",
                            col
                        )));
                    }
                    order_idx.push(idx);
                }
                let mut index_granularity: usize = 8192;
                let mut max_parts_before_merge: usize = 4;
                for (key, value) in &spec.settings {
                    let v = usize::try_from(*value).map_err(|_| {
                        DbError::new(format!("Setting '{}' value {} is too large", key, value))
                    })?;
                    match key.to_ascii_lowercase().as_str() {
                        "index_granularity" => {
                            if v == 0 {
                                return Err(DbError::new(
                                    "Setting index_granularity must be >= 1",
                                ));
                            }
                            index_granularity = v;
                        }
                        "max_parts_before_merge" => {
                            if v == 0 {
                                return Err(DbError::new(
                                    "Setting max_parts_before_merge must be >= 1",
                                ));
                            }
                            max_parts_before_merge = v;
                        }
                        _ => {
                            return Err(DbError::new(format!(
                                "Unknown MergeTree setting '{}' (supported: index_granularity, max_parts_before_merge)",
                                key
                            )))
                        }
                    }
                }
                Engine::MergeTree(mergetree::MergeTreeStore::new(
                    order_idx,
                    index_granularity,
                    max_parts_before_merge,
                ))
            }
        };
        Ok(Table {
            name: name.to_string(),
            schema: columns,
            engine,
        })
    }

    pub fn column_names(&self) -> Vec<String> {
        self.schema.iter().map(|c| c.name.clone()).collect()
    }

    /// Appends a block whose columns must match the table schema exactly
    /// (names, order and types). Returns the number of inserted rows.
    pub fn insert_block(&mut self, block: Block) -> Result<usize> {
        if block.names.len() != self.schema.len() {
            return Err(DbError::new(format!(
                "INSERT into '{}': expected {} columns, got {}",
                self.name,
                self.schema.len(),
                block.names.len()
            )));
        }
        for (i, col) in self.schema.iter().enumerate() {
            if block.names[i] != col.name || block.columns[i].dtype() != col.dtype {
                return Err(DbError::new(format!(
                    "INSERT into '{}': column {} does not match table schema",
                    self.name,
                    i + 1
                )));
            }
        }
        if block.num_rows == 0 {
            return Ok(0);
        }
        let rows = block.num_rows;
        match &mut self.engine {
            Engine::Memory(m) => m.insert(block),
            Engine::MergeTree(m) => m.insert(block.columns, rows)?,
        }
        Ok(rows)
    }

    /// Chooses the columns and row ranges a scan has to read, applying
    /// predicate-based pruning for MergeTree.
    pub fn plan_scan(&self, required: &[String], hints: &ScanHints) -> Result<ScanTask> {
        for name in required {
            if !self.schema.iter().any(|c| &c.name == name) {
                return Err(DbError::new(format!(
                    "Unknown column '{}' in table '{}'",
                    name, self.name
                )));
            }
        }
        let mut columns = Vec::new();
        for (i, col) in self.schema.iter().enumerate() {
            if required.iter().any(|r| r == &col.name) {
                columns.push(i);
            }
        }
        let mut resolved: Vec<(usize, ColumnBound)> = Vec::new();
        for bound in &hints.bounds {
            if let Some(idx) = self.schema.iter().position(|c| c.name == bound.column) {
                resolved.push((idx, bound.clone()));
            }
        }
        match &self.engine {
            Engine::Memory(m) => Ok(m.plan_scan(columns)),
            Engine::MergeTree(m) => Ok(m.plan_scan(columns, &resolved)),
        }
    }

    /// Materialises the blocks described by a scan task. Columns are named
    /// with table-local names; blocks are capped at `max_block_size` rows.
    pub fn read_scan(&self, task: &ScanTask, max_block_size: usize) -> Result<Vec<Block>> {
        let block_size = max_block_size.max(1);
        let names: Vec<String> = task
            .columns
            .iter()
            .map(|&i| self.schema[i].name.clone())
            .collect();
        let mut out = Vec::new();
        for chunk in &task.chunks {
            let mut pos = chunk.row_start;
            while pos < chunk.row_end {
                let len = (chunk.row_end - pos).min(block_size);
                let src = self.engine.source_columns(chunk.source);
                let mut cols: Vec<Column> = Vec::with_capacity(task.columns.len());
                for &ci in &task.columns {
                    let col = src.get(ci).ok_or_else(|| {
                        DbError::new("Internal error: scan column index out of range")
                    })?;
                    if col.len() < pos + len {
                        return Err(DbError::new(
                            "Internal error: scan row range out of bounds",
                        ));
                    }
                    cols.push(col.slice(pos, len));
                }
                out.push(Block::with_rows(len, names.clone(), cols)?);
                pos += len;
            }
        }
        Ok(out)
    }

    pub fn optimize(&mut self) -> Result<OptimizeOutcome> {
        match &mut self.engine {
            Engine::Memory(m) => {
                let rows = m.total_rows();
                let blocks = m.blocks.len();
                Ok(OptimizeOutcome {
                    parts_before: blocks,
                    parts_after: blocks,
                    rows,
                    merged: false,
                })
            }
            Engine::MergeTree(m) => m.optimize_final(),
        }
    }

    pub fn row_count(&self) -> usize {
        match &self.engine {
            Engine::Memory(m) => m.total_rows(),
            Engine::MergeTree(m) => m.parts.iter().map(|p| p.rows).sum(),
        }
    }

    pub fn part_summaries(&self) -> Vec<PartSummary> {
        self.engine.part_summaries()
    }
}
