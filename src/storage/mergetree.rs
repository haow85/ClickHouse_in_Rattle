//! `MergeTree`-style engine.
//!
//! Each INSERT creates an immutable *part* whose rows are sorted by the table's
//! `ORDER BY` key. A part stores:
//!
//! - a **sparse primary index**: one mark (first key tuple of a granule) per
//!   `index_granularity` rows, used to skip granules for range predicates on
//!   the leading key column;
//! - **per-column min/max** statistics, used to skip whole parts for range
//!   predicates on any column.
//!
//! When the number of active parts exceeds `max_parts_before_merge`, all parts
//! are merged into one (a synchronous stand-in for ClickHouse's background
//! merges). `OPTIMIZE TABLE t FINAL` forces the same merge.

use std::cmp::Ordering;

use crate::column::Column;
use crate::error::{DbError, Result};
use crate::storage::{
    ColumnBound, OptimizeOutcome, PartSummary, ScanChunk, ScanStats, ScanTask,
};
use crate::types::{compare_values, Value};

/// One immutable sorted part.
#[derive(Clone, Debug)]
pub struct Part {
    pub name: String,
    pub min_block: u64,
    pub max_block: u64,
    pub level: u64,
    pub rows: usize,
    /// Full-schema columns, sorted by the ORDER BY key.
    pub columns: Vec<Column>,
    /// First ORDER BY key tuple of every granule (empty tuple when the table
    /// has `ORDER BY tuple()`).
    pub marks: Vec<Vec<Value>>,
    /// First row offset of every granule.
    pub offsets: Vec<usize>,
    /// Per-column `(min, max)` over the whole part.
    pub minmax: Vec<(Value, Value)>,
}

#[derive(Clone, Debug)]
pub struct MergeTreeStore {
    /// Schema indices of the ORDER BY columns (primary key).
    pub order_by: Vec<usize>,
    pub index_granularity: usize,
    pub max_parts_before_merge: usize,
    pub parts: Vec<Part>,
    pub next_block: u64,
    pub parts_written: u64,
    pub merges: u64,
}

fn build_part(
    name: String,
    min_block: u64,
    max_block: u64,
    level: u64,
    columns: Vec<Column>,
    num_rows: usize,
    order_by: &[usize],
    granularity: usize,
) -> Result<Part> {
    if num_rows == 0 {
        return Err(DbError::new("Internal error: cannot build an empty part"));
    }
    let mut indices: Vec<usize> = (0..num_rows).collect();
    if !order_by.is_empty() {
        let keys: Vec<Vec<Value>> = (0..num_rows)
            .map(|r| order_by.iter().map(|&ci| columns[ci].get(r)).collect())
            .collect();
        indices.sort_by(|&a, &b| {
            for k in 0..keys[a].len() {
                let ord = compare_values(&keys[a][k], &keys[b][k]);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
    }
    let sorted_cols: Vec<Column> = columns.iter().map(|c| c.take(&indices)).collect();

    let granularity = granularity.max(1);
    let mut offsets: Vec<usize> = Vec::new();
    let mut off = 0usize;
    while off < num_rows {
        offsets.push(off);
        off += granularity;
    }
    let marks: Vec<Vec<Value>> = offsets
        .iter()
        .map(|&off| {
            order_by
                .iter()
                .map(|&ci| sorted_cols[ci].get(off))
                .collect()
        })
        .collect();

    let mut minmax: Vec<(Value, Value)> = Vec::with_capacity(sorted_cols.len());
    for col in &sorted_cols {
        let mm = col
            .min_max()
            .ok_or_else(|| DbError::new("Internal error: empty part column"))?;
        minmax.push(mm);
    }

    Ok(Part {
        name,
        min_block,
        max_block,
        level,
        rows: num_rows,
        columns: sorted_cols,
        marks,
        offsets,
        minmax,
    })
}

/// True when the part range `[min, max]` can contain a value satisfying the
/// bound.
fn range_intersects(min: &Value, max: &Value, bound: &ColumnBound) -> bool {
    if let Some((lo, inclusive)) = &bound.lower {
        let c = compare_values(max, lo);
        if c == Ordering::Less || (!*inclusive && c == Ordering::Equal) {
            return false;
        }
    }
    if let Some((hi, inclusive)) = &bound.upper {
        let c = compare_values(min, hi);
        if c == Ordering::Greater || (!*inclusive && c == Ordering::Equal) {
            return false;
        }
    }
    true
}

fn bound_is_empty(bound: &ColumnBound) -> bool {
    if let (Some((lo, lo_incl)), Some((hi, hi_incl))) = (&bound.lower, &bound.upper) {
        let c = compare_values(lo, hi);
        c == Ordering::Greater || (c == Ordering::Equal && !(*lo_incl && *hi_incl))
    } else {
        false
    }
}

impl MergeTreeStore {
    pub fn new(
        order_by: Vec<usize>,
        index_granularity: usize,
        max_parts_before_merge: usize,
    ) -> MergeTreeStore {
        MergeTreeStore {
            order_by,
            index_granularity: index_granularity.max(1),
            max_parts_before_merge: max_parts_before_merge.max(1),
            parts: Vec::new(),
            next_block: 0,
            parts_written: 0,
            merges: 0,
        }
    }

    /// Creates a new part from full-schema columns, then runs a merge if too
    /// many parts are active.
    pub fn insert(&mut self, columns: Vec<Column>, num_rows: usize) -> Result<()> {
        if num_rows == 0 {
            return Ok(());
        }
        self.next_block += 1;
        let block_id = self.next_block;
        let part = build_part(
            format!("all_{}_{}_0", block_id, block_id),
            block_id,
            block_id,
            0,
            columns,
            num_rows,
            &self.order_by,
            self.index_granularity,
        )?;
        self.parts.push(part);
        self.parts_written += 1;
        self.parts.sort_by_key(|p| p.min_block);
        if self.parts.len() > self.max_parts_before_merge {
            self.merge_all_parts()?;
        }
        Ok(())
    }

    /// Merges every active part into a single part (sorted k-way merge by the
    /// ORDER BY key).
    fn merge_all_parts(&mut self) -> Result<()> {
        if self.parts.len() <= 1 {
            return Ok(());
        }
        let parts = std::mem::take(&mut self.parts);
        let min_block = parts.iter().map(|p| p.min_block).min().unwrap_or(0);
        let max_block = parts.iter().map(|p| p.max_block).max().unwrap_or(0);
        let level = parts.iter().map(|p| p.level).max().unwrap_or(0) + 1;
        let rows: usize = parts.iter().map(|p| p.rows).sum();
        let mut all_columns = parts[0].columns.clone();
        for part in &parts[1..] {
            for (dst, src) in all_columns.iter_mut().zip(part.columns.iter()) {
                let joined = dst.concat(src)?;
                *dst = joined;
            }
        }
        let merged = build_part(
            format!("all_{}_{}_{}", min_block, max_block, level),
            min_block,
            max_block,
            level,
            all_columns,
            rows,
            &self.order_by,
            self.index_granularity,
        )?;
        self.parts = vec![merged];
        self.merges += 1;
        Ok(())
    }

    /// `OPTIMIZE TABLE t FINAL`: force all active parts into one.
    pub fn optimize_final(&mut self) -> Result<OptimizeOutcome> {
        let parts_before = self.parts.len();
        let rows: usize = self.parts.iter().map(|p| p.rows).sum();
        if parts_before > 1 {
            self.merge_all_parts()?;
        }
        Ok(OptimizeOutcome {
            parts_before,
            parts_after: self.parts.len(),
            rows,
            merged: parts_before > 1,
        })
    }

    /// Plans a scan: part pruning via min/max statistics, granule pruning via
    /// the sparse primary index on the leading ORDER BY column, and column
    /// pruning (only `columns` are read).
    pub fn plan_scan(&self, columns: Vec<usize>, bounds: &[(usize, ColumnBound)]) -> ScanTask {
        let mut stats = ScanStats {
            total_parts: self.parts.len(),
            total_rows: self.parts.iter().map(|p| p.rows as u64).sum(),
            ..ScanStats::default()
        };
        let mut chunks: Vec<ScanChunk> = Vec::new();

        let empty_range = bounds.iter().any(|(_, b)| bound_is_empty(b));
        if empty_range {
            for part in &self.parts {
                stats.total_granules += part.offsets.len();
            }
            return ScanTask {
                columns,
                chunks,
                stats,
            };
        }

        let pk_col = self.order_by.first().copied();
        for (pi, part) in self.parts.iter().enumerate() {
            let part_granules = part.offsets.len();
            stats.total_granules += part_granules;
            if part.rows == 0 {
                continue;
            }
            // Part-level pruning using per-column min/max statistics.
            let mut survives = true;
            for (ci, bound) in bounds {
                let (min, max) = &part.minmax[*ci];
                if !range_intersects(min, max, bound) {
                    survives = false;
                    break;
                }
            }
            if !survives {
                continue;
            }

            // Granule-level pruning using sparse primary index marks.
            let mut g_start = 0usize;
            let mut g_end = part_granules;
            if let Some(pk) = pk_col {
                if let Some((_, bound)) = bounds.iter().find(|(ci, _)| *ci == pk) {
                    let lead: Vec<&Value> = part.marks.iter().map(|m| &m[0]).collect();
                    if let Some((lo, _incl)) = &bound.lower {
                        let j = lead.partition_point(|m| compare_values(m, lo) == Ordering::Less);
                        g_start = if j < part_granules
                            && compare_values(lead[j], lo) == Ordering::Equal
                        {
                            j
                        } else {
                            j.saturating_sub(1)
                        };
                    }
                    if let Some((hi, _incl)) = &bound.upper {
                        let k = lead
                            .partition_point(|m| compare_values(m, hi) != Ordering::Greater);
                        g_end = k;
                    }
                }
            }
            if g_start >= g_end || g_start >= part_granules {
                continue;
            }
            let row_start = part.offsets[g_start];
            let row_end = if g_end >= part_granules {
                part.rows
            } else {
                part.offsets[g_end]
            };
            if row_start >= row_end {
                continue;
            }
            stats.selected_parts += 1;
            stats.selected_granules += g_end - g_start;
            stats.read_rows += (row_end - row_start) as u64;
            chunks.push(ScanChunk {
                source: pi,
                row_start,
                row_end,
            });
        }

        ScanTask {
            columns,
            chunks,
            stats,
        }
    }

    pub fn part_summaries(&self) -> Vec<PartSummary> {
        self.parts
            .iter()
            .map(|p| PartSummary {
                name: p.name.clone(),
                rows: p.rows,
                granules: p.offsets.len(),
            })
            .collect()
    }
}
