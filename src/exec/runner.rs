//! Executes a planned SELECT: scans (with pruning), hash join, filter, hash
//! aggregation, HAVING, DISTINCT, ORDER BY, LIMIT and projection.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::aggregate::Aggregator;
use crate::block::Block;
use crate::column::Column;
use crate::error::{DbError, Result};
use crate::eval::eval_expr;
use crate::exec::join::hash_join;
use crate::exec::plan::{SelectPlan, SortDir, SourcePlan};
use crate::result::{QueryResult, QueryStats};
use crate::storage::ScanStats;
use crate::types::{compare_values, KeyValue};
use crate::Database;

struct SourceOutput {
    blocks: Vec<Block>,
    stats: ScanStats,
}

fn qualified(blocks: Vec<Block>, alias: &str) -> Vec<Block> {
    let prefix = format!("{}.", alias);
    blocks
        .into_iter()
        .map(|b| b.rename_columns(|n| format!("{}{}", prefix, n)))
        .collect()
}

fn read_sources(db: &Database, plan: &SelectPlan, max_block_size: usize) -> Result<SourceOutput> {
    match &plan.source {
        SourcePlan::None => Ok(SourceOutput {
            blocks: vec![Block::empty_with_rows(1)],
            stats: ScanStats::default(),
        }),
        SourcePlan::Table(scan) => {
            let table = db
                .table(&scan.table)
                .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", scan.display_name)))?;
            let raw = table.read_scan(&scan.task, max_block_size)?;
            Ok(SourceOutput {
                blocks: qualified(raw, &scan.alias),
                stats: scan.task.stats.clone(),
            })
        }
        SourcePlan::Join(join) => {
            let left_table = db
                .table(&join.left.table)
                .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", join.left.display_name)))?;
            let right_table = db
                .table(&join.right.table)
                .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", join.right.display_name)))?;
            let raw_left = left_table.read_scan(&join.left.task, max_block_size)?;
            let raw_right = right_table.read_scan(&join.right.task, max_block_size)?;
            let left_blocks = qualified(raw_left, &join.left.alias);
            let right_blocks = qualified(raw_right, &join.right.alias);
            let blocks = hash_join(&left_blocks, &right_blocks, join)?;
            let mut stats = join.left.task.stats.clone();
            stats.merge(&join.right.task.stats);
            Ok(SourceOutput { blocks, stats })
        }
    }
}

fn apply_filter(blocks: Vec<Block>, expr: &crate::sql::ast::Expr) -> Result<Vec<Block>> {
    let mut out = Vec::new();
    for block in blocks {
        if block.num_rows == 0 {
            continue;
        }
        let cond = eval_expr(expr, &block)?;
        let mask = cond.truthy()?;
        let filtered = block.filter(&mask);
        if filtered.num_rows > 0 {
            out.push(filtered);
        }
    }
    Ok(out)
}

fn project(plan: &SelectPlan, block: &Block) -> Result<Block> {
    let mut names: Vec<String> = Vec::with_capacity(plan.select.len());
    let mut columns: Vec<Column> = Vec::with_capacity(plan.select.len());
    for p in &plan.select {
        let col = eval_expr(&p.expr, block)?;
        if col.len() != block.num_rows {
            return Err(DbError::new(format!(
                "Internal error: projection '{}' produced {} rows, expected {}",
                p.name,
                col.len(),
                block.num_rows
            )));
        }
        if col.dtype() != p.dtype {
            return Err(DbError::new(format!(
                "Internal error: projection '{}' produced type {}, inferred {}",
                p.name,
                col.dtype().name(),
                p.dtype.name()
            )));
        }
        names.push(p.name.clone());
        columns.push(col);
    }
    Block::from_columns(names, columns)
}

fn dedup_rows(block: Block) -> Block {
    let mut seen: HashSet<Vec<KeyValue>> = HashSet::new();
    let mut keep: Vec<usize> = Vec::new();
    for r in 0..block.num_rows {
        let mut key: Vec<KeyValue> = Vec::with_capacity(block.columns.len());
        for c in &block.columns {
            key.push(KeyValue::from_value(&c.get(r)));
        }
        if seen.insert(key) {
            keep.push(r);
        }
    }
    block.take(&keep)
}

/// Sorts a projected block by output column indices (SELECT DISTINCT path).
fn sort_output_block(block: Block, keys: &[(usize, SortDir)]) -> Block {
    let n = block.num_rows;
    let mut indices: Vec<usize> = (0..n).collect();
    indices.sort_by(|&a, &b| {
        for (col_idx, dir) in keys {
            let va = block.columns[*col_idx].get(a);
            let vb = block.columns[*col_idx].get(b);
            let ord = compare_values(&va, &vb);
            let ord = if *dir == SortDir::Desc {
                ord.reverse()
            } else {
                ord
            };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    });
    block.take(&indices)
}

fn apply_limit(block: Block, limit: Option<usize>, offset: usize) -> Block {
    let n = block.num_rows;
    if offset >= n {
        return block.slice(0, 0);
    }
    let available = n - offset;
    let take = match limit {
        Some(l) => l.min(available),
        None => available,
    };
    if offset == 0 && take == n {
        block
    } else {
        block.slice(offset, take)
    }
}

fn build_result(plan: &SelectPlan, block: Block, stats: ScanStats) -> Result<QueryResult> {
    if block.columns.len() != plan.result_schema.len() {
        return Err(DbError::new(
            "Internal error: result column count does not match planned schema",
        ));
    }
    let mut rows: Vec<Vec<crate::types::Value>> = Vec::with_capacity(block.num_rows);
    for r in 0..block.num_rows {
        let mut row = Vec::with_capacity(block.columns.len());
        for c in &block.columns {
            row.push(c.get(r));
        }
        rows.push(row);
    }
    Ok(QueryResult {
        schema: plan.result_schema.clone(),
        rows,
        stats: QueryStats::from_scan(&stats),
    })
}

pub fn run_select(db: &Database, plan: &SelectPlan, max_block_size: usize) -> Result<QueryResult> {
    // ---- 1. Scan sources (and hash-join when present) ----
    let source = read_sources(db, plan, max_block_size)?;
    let stats = source.stats;
    let mut blocks = source.blocks;

    // ---- 2. WHERE ----
    if let Some(w) = &plan.where_expr {
        blocks = apply_filter(blocks, w)?;
    }

    // ---- 3. Aggregation + HAVING ----
    let pre_block: Block = if let Some(agg) = &plan.aggregate {
        let mut aggregator = Aggregator::new(agg.aggs.clone(), agg.group_exprs.clone(), agg.group_types.clone());
        for b in &blocks {
            aggregator.consume(b)?;
        }
        let mut agg_block = aggregator.finish()?;
        if let Some(h) = &plan.having {
            if agg_block.num_rows > 0 {
                let cond = eval_expr(h, &agg_block)?;
                let mask = cond.truthy()?;
                agg_block = agg_block.filter(&mask);
            }
        }
        agg_block
    } else {
        if let Some(h) = &plan.having {
            blocks = apply_filter(blocks, h)?;
        }
        if blocks.is_empty() {
            Block::empty_with_schema(&plan.pre_schema)
        } else {
            Block::concat(&blocks)?
        }
    };

    // ---- 4. DISTINCT path: project, deduplicate, then sort on output ----
    if plan.distinct {
        let out_block = project(plan, &pre_block)?;
        let mut deduped = dedup_rows(out_block);
        if !plan.distinct_order.is_empty() {
            deduped = sort_output_block(deduped, &plan.distinct_order);
        }
        let limited = apply_limit(deduped, plan.limit, plan.offset);
        return build_result(plan, limited, stats);
    }

    // ---- 5. ORDER BY on the pre-projection block ----
    let mut sorted_pre = pre_block;
    if !plan.order_by.is_empty() {
        let mut key_cols: Vec<Column> = Vec::with_capacity(plan.order_by.len());
        for (e, _) in &plan.order_by {
            key_cols.push(eval_expr(e, &sorted_pre)?);
        }
        let n = sorted_pre.num_rows;
        let mut indices: Vec<usize> = (0..n).collect();
        indices.sort_by(|&a, &b| {
            for (k, (_, dir)) in plan.order_by.iter().enumerate() {
                let va = key_cols[k].get(a);
                let vb = key_cols[k].get(b);
                let ord = compare_values(&va, &vb);
                let ord = if *dir == SortDir::Desc {
                    ord.reverse()
                } else {
                    ord
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
        sorted_pre = sorted_pre.take(&indices);
    }

    // ---- 6. Projection + LIMIT ----
    let out_block = project(plan, &sorted_pre)?;
    let limited = apply_limit(out_block, plan.limit, plan.offset);
    build_result(plan, limited, stats)
}
