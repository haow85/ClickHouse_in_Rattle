//! Hash join for INNER JOIN with at least one equality key.

use std::collections::HashMap;

use crate::block::Block;
use crate::column::Column;
use crate::error::{DbError, Result};
use crate::eval::eval_expr;
use crate::exec::plan::JoinPlan;
use crate::types::KeyValue;

/// Joins all left blocks against the materialised right side. Output blocks
/// carry the left columns followed by the right columns (flattened names).
pub fn hash_join(left_blocks: &[Block], right_blocks: &[Block], join: &JoinPlan) -> Result<Vec<Block>> {
    if left_blocks.is_empty() || right_blocks.is_empty() {
        return Ok(Vec::new());
    }
    let right_all = Block::concat(right_blocks)?;

    // Build the right-side hash table: key -> list of right row indices.
    let mut right_keys: Vec<Column> = Vec::with_capacity(join.key_pairs.len());
    for (_, rexpr, key_dtype) in &join.key_pairs {
        right_keys.push(eval_expr(rexpr, &right_all)?.cast(*key_dtype)?);
    }
    let mut table: HashMap<Vec<KeyValue>, Vec<usize>> = HashMap::new();
    for r in 0..right_all.num_rows {
        let mut key: Vec<KeyValue> = Vec::with_capacity(right_keys.len());
        for c in &right_keys {
            key.push(KeyValue::from_value(&c.get(r)));
        }
        table.entry(key).or_default().push(r);
    }

    let mut out: Vec<Block> = Vec::new();
    for left in left_blocks {
        if left.num_rows == 0 {
            continue;
        }
        let mut left_keys: Vec<Column> = Vec::with_capacity(join.key_pairs.len());
        for (lexpr, _, key_dtype) in &join.key_pairs {
            left_keys.push(eval_expr(lexpr, left)?.cast(*key_dtype)?);
        }
        let mut left_indices: Vec<usize> = Vec::new();
        let mut right_indices: Vec<usize> = Vec::new();
        for r in 0..left.num_rows {
            let mut key: Vec<KeyValue> = Vec::with_capacity(left_keys.len());
            for c in &left_keys {
                key.push(KeyValue::from_value(&c.get(r)));
            }
            if let Some(matches) = table.get(&key) {
                for &rr in matches {
                    left_indices.push(r);
                    right_indices.push(rr);
                }
            }
        }
        if left_indices.is_empty() {
            continue;
        }
        let mut names: Vec<String> = left.names.clone();
        names.extend(right_all.names.iter().cloned());
        let mut columns: Vec<Column> = Vec::with_capacity(names.len());
        for c in &left.columns {
            columns.push(c.take(&left_indices));
        }
        for c in &right_all.columns {
            columns.push(c.take(&right_indices));
        }
        let mut joined = Block::from_columns(names, columns)?;

        // Residual ON conjuncts are evaluated on the joined rows.
        for cond in &join.residual {
            let cond_col = eval_expr(cond, &joined)?;
            let mask = cond_col.truthy()?;
            joined = joined.filter(&mask);
            if joined.num_rows == 0 {
                break;
            }
        }
        if joined.num_rows > 0 {
            out.push(joined);
        }
    }

    if out.is_empty() {
        return Ok(out);
    }
    // Sanity check: every joined block must share the same layout.
    let first_names = &out[0].names;
    for b in &out[1..] {
        if &b.names != first_names {
            return Err(DbError::new("Internal error: join produced inconsistent block layouts"));
        }
    }
    Ok(out)
}
