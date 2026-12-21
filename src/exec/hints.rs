//! Extracts predicate bounds (`column <op> constant`) from a `WHERE` clause so
//! MergeTree can prune parts (min/max statistics) and granules (sparse primary
//! index). The bounds are hints only: the executor still applies the full
//! `WHERE` filter, so an over-approximation is always correct.

use std::cmp::Ordering;

use crate::block::{find_column, ColumnDef};
use crate::eval::eval_const;
use crate::sql::ast::{BinaryOp, Expr};
use crate::storage::{ColumnBound, ScanHints};

fn split_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        op: BinaryOp::And,
        left,
        right,
    } = expr
    {
        split_conjuncts(left, out);
        split_conjuncts(right, out);
    } else {
        out.push(expr);
    }
}

fn flip(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Le => BinaryOp::Ge,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Ge => BinaryOp::Le,
        other => other,
    }
}

fn is_col_ref(expr: &Expr) -> bool {
    matches!(expr, Expr::Ident { .. })
}

fn merge_lower(slot: &mut Option<(crate::types::Value, bool)>, value: crate::types::Value, inclusive: bool) {
    match slot {
        None => *slot = Some((value, inclusive)),
        Some((current, current_inclusive)) => match crate::types::compare_values(&value, current) {
            Ordering::Greater => *slot = Some((value, inclusive)),
            Ordering::Equal => *current_inclusive = *current_inclusive && inclusive,
            Ordering::Less => {}
        },
    }
}

fn merge_upper(slot: &mut Option<(crate::types::Value, bool)>, value: crate::types::Value, inclusive: bool) {
    match slot {
        None => *slot = Some((value, inclusive)),
        Some((current, current_inclusive)) => match crate::types::compare_values(&value, current) {
            Ordering::Less => *slot = Some((value, inclusive)),
            Ordering::Equal => *current_inclusive = *current_inclusive && inclusive,
            Ordering::Greater => {}
        },
    }
}

/// Collects bounds for columns of one table. `source_schema` uses flattened
/// `alias.column` names and `owner[i] = (table_index, local_column_index)`.
pub fn extract_hints(
    where_expr: &Expr,
    source_schema: &[ColumnDef],
    owner: &[(usize, usize)],
    table_index: usize,
    local_schema: &[ColumnDef],
) -> ScanHints {
    let mut hints = ScanHints::default();
    let mut conjuncts: Vec<&Expr> = Vec::new();
    split_conjuncts(where_expr, &mut conjuncts);

    for conj in conjuncts {
        let Expr::Binary { op, left, right } = conj else {
            continue;
        };
        if !matches!(
            op,
            BinaryOp::Eq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ) {
            continue;
        }
        let (col_expr, const_expr, op) = if is_col_ref(left) && !right.has_idents() {
            (left.as_ref(), right.as_ref(), *op)
        } else if is_col_ref(right) && !left.has_idents() {
            (right.as_ref(), left.as_ref(), flip(*op))
        } else {
            continue;
        };
        let Expr::Ident { qualifier, name } = col_expr else {
            continue;
        };
        let idx = match find_column(source_schema, qualifier.as_deref(), name) {
            Ok(i) => i,
            Err(_) => continue,
        };
        let (t_idx, local_idx) = owner[idx];
        if t_idx != table_index {
            continue;
        }
        let dtype = local_schema[local_idx].dtype;
        let value = match eval_const(const_expr) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let value = match value.cast_to(dtype) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let local_name = local_schema[local_idx].name.clone();
        let bound = match hints.bounds.iter_mut().find(|b| b.column == local_name) {
            Some(b) => b,
            None => {
                hints.bounds.push(ColumnBound {
                    column: local_name,
                    lower: None,
                    upper: None,
                });
                hints.bounds.last_mut().unwrap()
            }
        };
        match op {
            BinaryOp::Eq => {
                merge_lower(&mut bound.lower, value.clone(), true);
                merge_upper(&mut bound.upper, value, true);
            }
            BinaryOp::Gt => merge_lower(&mut bound.lower, value, false),
            BinaryOp::Ge => merge_lower(&mut bound.lower, value, true),
            BinaryOp::Lt => merge_upper(&mut bound.upper, value, false),
            BinaryOp::Le => merge_upper(&mut bound.upper, value, true),
            _ => {}
        }
    }
    hints
}
