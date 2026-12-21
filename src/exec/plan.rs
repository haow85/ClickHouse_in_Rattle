//! Query planning for SELECT: name resolution, alias expansion, aggregate
//! rewriting, join planning, scan planning with pruning, and EXPLAIN output.

use crate::aggregate::{
    agg_name, aggregate_output_type, canonical_aggregate, key_name, AggSpec,
};
use crate::block::{find_column, ColumnDef};
use crate::column::common_type;
use crate::error::{DbError, Result};
use crate::eval::infer_type;
use crate::exec::hints::extract_hints;
use crate::functions::is_aggregate;
use crate::sql::ast::*;
use crate::storage::{ScanHints, ScanTask};
use crate::types::{DataType, Value};
use crate::Database;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

/// One output column of a SELECT.
#[derive(Clone, Debug)]
pub struct Projection {
    pub name: String,
    /// Expression rewritten over the pre-projection block (aggregate/group
    /// placeholders in the aggregated case).
    pub expr: Expr,
    pub dtype: DataType,
}

/// Aggregation stage description.
#[derive(Clone, Debug)]
pub struct AggPlan {
    pub group_exprs: Vec<Expr>,
    pub group_types: Vec<DataType>,
    pub aggs: Vec<AggSpec>,
}

/// Planned scan of one table.
#[derive(Clone, Debug)]
pub struct TableScanPlan {
    /// Catalog key (short table name).
    pub table: String,
    /// Table name as written in the query (used in EXPLAIN).
    pub display_name: String,
    /// Alias (or short table name) used to qualify columns.
    pub alias: String,
    pub engine_name: &'static str,
    /// Required table-local columns, in table schema order.
    pub required: Vec<String>,
    pub task: ScanTask,
    pub hints: ScanHints,
}

#[derive(Clone, Debug)]
pub struct JoinPlan {
    pub left: TableScanPlan,
    pub right: TableScanPlan,
    /// Equi-join key pairs: `(expr over left block, expr over right block,
    /// common key type both sides are cast to)`.
    pub key_pairs: Vec<(Expr, Expr, DataType)>,
    /// Additional ON conjuncts evaluated on the joined block.
    pub residual: Vec<Expr>,
}

#[derive(Clone, Debug)]
pub enum SourcePlan {
    None,
    Table(TableScanPlan),
    Join(Box<JoinPlan>),
}

/// Fully planned SELECT statement.
#[derive(Clone, Debug)]
pub struct SelectPlan {
    pub source: SourcePlan,
    /// Full qualified schema of the FROM/JOIN result (validation schema).
    pub source_schema: Vec<ColumnDef>,
    /// Columns carried by the pre-projection block (pruned source columns, or
    /// the aggregation output schema).
    pub pre_schema: Vec<ColumnDef>,
    pub where_expr: Option<Expr>,
    pub aggregate: Option<AggPlan>,
    pub select: Vec<Projection>,
    pub having: Option<Expr>,
    pub order_by: Vec<(Expr, SortDir)>,
    /// For SELECT DISTINCT: sort keys as output column indices.
    pub distinct_order: Vec<(usize, SortDir)>,
    pub distinct: bool,
    pub limit: Option<usize>,
    pub offset: usize,
    pub result_schema: Vec<ColumnDef>,
}

struct TableBinding {
    catalog: String,
    display: String,
    alias: String,
    local_schema: Vec<ColumnDef>,
}

#[derive(Clone, Debug)]
struct RawAgg {
    func: String,
    args: Vec<Expr>,
    distinct: bool,
}

struct JoinOnPlan {
    on_norm: Expr,
    key_pairs: Vec<(Expr, Expr, DataType)>,
    residual: Vec<Expr>,
}

fn load_binding(db: &Database, table_ref: &TableRef) -> Result<TableBinding> {
    let catalog = crate::resolve_table_name(&table_ref.name)?;
    let table = db
        .table(&catalog)
        .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", table_ref.name)))?;
    let alias = table_ref
        .alias
        .clone()
        .unwrap_or_else(|| catalog.clone());
    Ok(TableBinding {
        catalog,
        display: table_ref.name.clone(),
        alias,
        local_schema: table.schema.clone(),
    })
}

fn split_and<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        op: BinaryOp::And,
        left,
        right,
    } = expr
    {
        split_and(left, out);
        split_and(right, out);
    } else {
        out.push(expr);
    }
}

// ----------------------------------------------------------------------
// Alias expansion and identifier normalisation
// ----------------------------------------------------------------------

fn expand_aliases(expr: &Expr, aliases: &[(String, Expr)]) -> Result<Expr> {
    let mut visiting: Vec<String> = Vec::new();
    expand_inner(expr, aliases, &mut visiting)
}

fn expand_inner(expr: &Expr, aliases: &[(String, Expr)], visiting: &mut Vec<String>) -> Result<Expr> {
    match expr {
        Expr::Ident {
            qualifier: None,
            name,
        } => {
            if let Some((_, aliased)) = aliases.iter().find(|(n, _)| n == name) {
                // `a AS a` is an identity alias, not a cycle.
                if matches!(aliased, Expr::Ident { qualifier: None, name: inner } if inner == name) {
                    return Ok(expr.clone());
                }
                if visiting.iter().any(|v| v == name) {
                    return Err(DbError::new(format!("Cyclic alias '{}'", name)));
                }
                visiting.push(name.clone());
                let out = expand_inner(aliased, aliases, visiting)?;
                visiting.pop();
                return Ok(out);
            }
            Ok(expr.clone())
        }
        Expr::Ident { .. } | Expr::Star { .. } | Expr::Literal(_) => Ok(expr.clone()),
        Expr::Call {
            name,
            args,
            distinct,
        } => {
            let mut new_args = Vec::with_capacity(args.len());
            for a in args {
                new_args.push(expand_inner(a, aliases, visiting)?);
            }
            Ok(Expr::Call {
                name: name.clone(),
                args: new_args,
                distinct: *distinct,
            })
        }
        Expr::Cast { expr, dtype } => Ok(Expr::Cast {
            expr: Box::new(expand_inner(expr, aliases, visiting)?),
            dtype: *dtype,
        }),
        Expr::Unary { op, expr } => Ok(Expr::Unary {
            op: op.clone(),
            expr: Box::new(expand_inner(expr, aliases, visiting)?),
        }),
        Expr::Binary { op, left, right } => Ok(Expr::Binary {
            op: *op,
            left: Box::new(expand_inner(left, aliases, visiting)?),
            right: Box::new(expand_inner(right, aliases, visiting)?),
        }),
    }
}

/// Rewrites every column reference into its canonical flattened name
/// (`alias.column`) as it appears in `source_schema`, validating identifiers
/// on the way. `Star` nodes are preserved so that `count(*)` and misplaced
/// stars are handled by later stages.
fn normalize_expr(expr: &Expr, schema: &[ColumnDef]) -> Result<Expr> {
    match expr {
        Expr::Ident { qualifier, name } => {
            let idx = find_column(schema, qualifier.as_deref(), name)?;
            Ok(Expr::ident(&schema[idx].name))
        }
        Expr::Star { .. } | Expr::Literal(_) => Ok(expr.clone()),
        Expr::Call {
            name,
            args,
            distinct,
        } => {
            let mut new_args = Vec::with_capacity(args.len());
            for a in args {
                new_args.push(normalize_expr(a, schema)?);
            }
            Ok(Expr::Call {
                name: name.clone(),
                args: new_args,
                distinct: *distinct,
            })
        }
        Expr::Cast { expr, dtype } => Ok(Expr::Cast {
            expr: Box::new(normalize_expr(expr, schema)?),
            dtype: *dtype,
        }),
        Expr::Unary { op, expr } => Ok(Expr::Unary {
            op: op.clone(),
            expr: Box::new(normalize_expr(expr, schema)?),
        }),
        Expr::Binary { op, left, right } => Ok(Expr::Binary {
            op: *op,
            left: Box::new(normalize_expr(left, schema)?),
            right: Box::new(normalize_expr(right, schema)?),
        }),
    }
}

/// Which table (index into `bindings`) an expression references: `Some(t)`
/// when every identifier belongs to table `t`, `None` when there are no
/// identifiers or when identifiers from several tables are mixed.
fn expr_table(expr: &Expr, source_schema: &[ColumnDef], owner: &[(usize, usize)]) -> Result<Option<usize>> {
    let mut idents: Vec<(Option<String>, String)> = Vec::new();
    expr.collect_idents(&mut idents);
    let mut table: Option<usize> = None;
    for (q, n) in &idents {
        let idx = find_column(source_schema, q.as_deref(), n)?;
        let t = owner[idx].0;
        match table {
            None => table = Some(t),
            Some(prev) if prev != t => return Ok(None),
            _ => {}
        }
    }
    Ok(table)
}

// ----------------------------------------------------------------------
// Aggregate / group-key rewriting
// ----------------------------------------------------------------------

fn rewrite_aggregates(expr: &Expr, aggs: &mut Vec<RawAgg>) -> Result<Expr> {
    match expr {
        Expr::Call {
            name,
            args,
            distinct,
        } if is_aggregate(name) => {
            for a in args {
                if a.contains_aggregate() {
                    return Err(DbError::new(format!(
                        "Aggregate function arguments cannot contain aggregate functions: '{}'",
                        a.display_name()
                    )));
                }
            }
            let func = canonical_aggregate(name);
            if let Some(idx) = aggs
                .iter()
                .position(|a| a.func == func && a.args == *args && a.distinct == *distinct)
            {
                return Ok(Expr::ident(&agg_name(idx)));
            }
            aggs.push(RawAgg {
                func,
                args: args.clone(),
                distinct: *distinct,
            });
            Ok(Expr::ident(&agg_name(aggs.len() - 1)))
        }
        Expr::Call {
            name,
            args,
            distinct,
        } => {
            if *distinct {
                return Err(DbError::new(format!(
                    "DISTINCT is only supported in count(DISTINCT x), not in {}()",
                    name
                )));
            }
            let mut new_args = Vec::with_capacity(args.len());
            for a in args {
                new_args.push(rewrite_aggregates(a, aggs)?);
            }
            Ok(Expr::Call {
                name: name.clone(),
                args: new_args,
                distinct: *distinct,
            })
        }
        Expr::Cast { expr, dtype } => Ok(Expr::Cast {
            expr: Box::new(rewrite_aggregates(expr, aggs)?),
            dtype: *dtype,
        }),
        Expr::Unary { op, expr } => Ok(Expr::Unary {
            op: op.clone(),
            expr: Box::new(rewrite_aggregates(expr, aggs)?),
        }),
        Expr::Binary { op, left, right } => Ok(Expr::Binary {
            op: *op,
            left: Box::new(rewrite_aggregates(left, aggs)?),
            right: Box::new(rewrite_aggregates(right, aggs)?),
        }),
        other => Ok(other.clone()),
    }
}

/// Replaces sub-expressions structurally equal to a GROUP BY key with the
/// internal key placeholder column.
fn rewrite_group_refs(expr: &Expr, group_by: &[Expr]) -> Expr {
    if let Some(idx) = group_by.iter().position(|g| g == expr) {
        return Expr::ident(&key_name(idx));
    }
    match expr {
        Expr::Call {
            name,
            args,
            distinct,
        } => Expr::Call {
            name: name.clone(),
            args: args.iter().map(|a| rewrite_group_refs(a, group_by)).collect(),
            distinct: *distinct,
        },
        Expr::Cast { expr, dtype } => Expr::Cast {
            expr: Box::new(rewrite_group_refs(expr, group_by)),
            dtype: *dtype,
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: op.clone(),
            expr: Box::new(rewrite_group_refs(expr, group_by)),
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: *op,
            left: Box::new(rewrite_group_refs(left, group_by)),
            right: Box::new(rewrite_group_refs(right, group_by)),
        },
        other => other.clone(),
    }
}

/// After aggregate rewriting, only key/aggregate placeholders may remain as
/// column references.
fn validate_post_agg(expr: &Expr, agg_schema: &[ColumnDef]) -> Result<()> {
    match expr {
        Expr::Ident { qualifier, name } => {
            let ok = qualifier.is_none() && agg_schema.iter().any(|c| c.name == *name);
            if !ok {
                return Err(DbError::new(format!(
                    "Column '{}' is not under an aggregate function and not in GROUP BY",
                    name
                )));
            }
            Ok(())
        }
        Expr::Star { .. } => Err(DbError::new("Unexpected '*' in expression")),
        Expr::Literal(_) => Ok(()),
        Expr::Call { args, .. } => {
            for a in args {
                validate_post_agg(a, agg_schema)?;
            }
            Ok(())
        }
        Expr::Cast { expr, .. } | Expr::Unary { expr, .. } => validate_post_agg(expr, agg_schema),
        Expr::Binary { left, right, .. } => {
            validate_post_agg(left, agg_schema)?;
            validate_post_agg(right, agg_schema)
        }
    }
}

fn build_agg_spec(raw: &RawAgg, schema: &[ColumnDef]) -> Result<AggSpec> {
    let mut func = raw.func.clone();
    let mut arg_exprs: Vec<&Expr> = Vec::new();
    if raw.distinct {
        if raw.func != "count" {
            return Err(DbError::new(format!(
                "DISTINCT is only supported in count(DISTINCT x), not in {}()",
                raw.func
            )));
        }
        if raw.args.len() != 1 || matches!(raw.args[0], Expr::Star { .. }) {
            return Err(DbError::new(
                "count(DISTINCT x) expects exactly one non-star argument",
            ));
        }
        func = "uniqexact".to_string();
        arg_exprs.push(&raw.args[0]);
    } else if raw.func == "count" {
        if raw.args.len() > 1 {
            return Err(DbError::new(format!(
                "Aggregate function count expects at most 1 argument, got {}",
                raw.args.len()
            )));
        }
        if let Some(a) = raw.args.first() {
            if !matches!(a, Expr::Star { .. }) {
                // Validates the argument; non-nullable columns make count(x)
                // equivalent to count(*), so the value is not read.
                infer_type(a, schema)?;
            }
        }
    } else {
        if raw.args.len() != 1 {
            return Err(DbError::new(format!(
                "Aggregate function {} expects exactly 1 argument, got {}",
                raw.func,
                raw.args.len()
            )));
        }
        if matches!(raw.args[0], Expr::Star { .. }) {
            return Err(DbError::new(format!(
                "Aggregate function {} does not support '*' as its argument",
                raw.func
            )));
        }
        arg_exprs.push(&raw.args[0]);
    }

    let mut arg_types: Vec<DataType> = Vec::new();
    for a in &arg_exprs {
        arg_types.push(infer_type(a, schema)?);
    }
    if (func == "sum" || func == "avg") && !arg_types[0].is_numeric() {
        return Err(DbError::new(format!(
            "Aggregate function {} requires a numeric argument, got {}",
            func,
            arg_types[0].name()
        )));
    }
    let output_type = aggregate_output_type(&func, &arg_types)?;
    let arg = if func == "count" {
        None
    } else {
        Some(arg_exprs[0].clone())
    };
    Ok(AggSpec {
        func,
        arg,
        output_type,
    })
}

// ----------------------------------------------------------------------
// SELECT planning
// ----------------------------------------------------------------------

pub fn plan_select(db: &Database, stmt: &SelectStmt) -> Result<SelectPlan> {
    // ---- 1. Bind FROM and optional JOIN ----
    let mut bindings: Vec<TableBinding> = Vec::new();
    if let Some(from) = &stmt.from {
        bindings.push(load_binding(db, from)?);
        if let Some(join) = &stmt.join {
            let b = load_binding(db, &join.table)?;
            if bindings.iter().any(|t| t.alias == b.alias) {
                return Err(DbError::new(format!(
                    "Table alias '{}' is used more than once; use distinct aliases for joined tables",
                    b.alias
                )));
            }
            bindings.push(b);
        }
    }
    let mut source_schema: Vec<ColumnDef> = Vec::new();
    let mut owner: Vec<(usize, usize)> = Vec::new();
    for (ti, b) in bindings.iter().enumerate() {
        for (ci, c) in b.local_schema.iter().enumerate() {
            source_schema.push(ColumnDef::new(
                format!("{}.{}", b.alias, c.name),
                c.dtype,
            ));
            owner.push((ti, ci));
        }
    }

    // ---- 2. Select list: expand `*`, expand aliases left to right, normalise ----
    let mut expanded: Vec<SelectItem> = Vec::new();
    for item in &stmt.items {
        match &item.expr {
            Expr::Star { qualifier: None } => {
                if bindings.is_empty() {
                    return Err(DbError::new("SELECT * requires a FROM clause"));
                }
                for c in &source_schema {
                    expanded.push(SelectItem {
                        expr: Expr::ident(&c.name),
                        alias: None,
                    });
                }
            }
            Expr::Star {
                qualifier: Some(q),
            } => {
                let prefix = format!("{}.", q);
                let matched: Vec<ColumnDef> = source_schema
                    .iter()
                    .filter(|c| c.name.starts_with(&prefix))
                    .cloned()
                    .collect();
                if matched.is_empty() {
                    return Err(DbError::new(format!(
                        "Unknown table qualifier '{}' in {}.*",
                        q, q
                    )));
                }
                for c in matched {
                    expanded.push(SelectItem {
                        expr: Expr::ident(&c.name),
                        alias: None,
                    });
                }
            }
            _ => expanded.push(item.clone()),
        }
    }

    let mut item_names: Vec<String> = Vec::with_capacity(expanded.len());
    let mut item_exprs: Vec<Expr> = Vec::with_capacity(expanded.len());
    let mut aliases: Vec<(String, Expr)> = Vec::new();
    for item in &expanded {
        let name = match &item.alias {
            Some(a) => a.clone(),
            None => match &item.expr {
                Expr::Ident { name, .. } => {
                    name.rsplit('.').next().unwrap_or(name).to_string()
                }
                other => other.display_name(),
            },
        };
        let with_alias = expand_aliases(&item.expr, &aliases)?;
        let normalized = normalize_expr(&with_alias, &source_schema)?;
        if let Some(a) = &item.alias {
            if aliases.iter().any(|(n, _)| n == a) {
                return Err(DbError::new(format!(
                    "Duplicate alias '{}' in SELECT list",
                    a
                )));
            }
            aliases.push((a.clone(), normalized.clone()));
        }
        item_names.push(name);
        item_exprs.push(normalized);
    }

    // ---- 3. WHERE (aliases are not expanded here) ----
    let where_norm = match &stmt.where_clause {
        Some(w) => {
            let n = normalize_expr(w, &source_schema)?;
            let t = infer_type(&n, &source_schema)?;
            if !t.is_numeric() {
                return Err(DbError::new(format!(
                    "WHERE condition must be numeric or boolean, got {}",
                    t.name()
                )));
            }
            Some(n)
        }
        None => None,
    };

    // ---- 4. GROUP BY / HAVING / ORDER BY ----
    let mut group_by: Vec<Expr> = Vec::new();
    for g in &stmt.group_by {
        let expanded_g = expand_aliases(g, &aliases)?;
        let n = normalize_expr(&expanded_g, &source_schema)?;
        if n.contains_aggregate() {
            return Err(DbError::new(format!(
                "Aggregate function found in GROUP BY expression '{}'",
                g.display_name()
            )));
        }
        group_by.push(n);
    }
    let having_expanded = match &stmt.having {
        Some(h) => Some(normalize_expr(&expand_aliases(h, &aliases)?, &source_schema)?),
        None => None,
    };
    let mut order_expanded: Vec<(Expr, SortDir)> = Vec::new();
    for ob in &stmt.order_by {
        let mut e = ob.expr.clone();
        if let Expr::Literal(Value::UInt(p)) = &e {
            let p = *p as usize;
            if p >= 1 && p <= item_exprs.len() {
                e = item_exprs[p - 1].clone();
            } else {
                return Err(DbError::new(format!(
                    "ORDER BY position {} is not in the select list (1..{})",
                    p,
                    item_exprs.len()
                )));
            }
        }
        let expanded_e = expand_aliases(&e, &aliases)?;
        let n = normalize_expr(&expanded_e, &source_schema)?;
        order_expanded.push((n, if ob.desc { SortDir::Desc } else { SortDir::Asc }));
    }

    // ---- 5. JOIN ON analysis ----
    let mut join_info: Option<JoinOnPlan> = None;
    if let Some(join) = &stmt.join {
        let on_norm = normalize_expr(&join.on, &source_schema)?;
        let mut conjuncts: Vec<&Expr> = Vec::new();
        split_and(&on_norm, &mut conjuncts);
        let mut key_pairs: Vec<(Expr, Expr, DataType)> = Vec::new();
        let mut residual: Vec<Expr> = Vec::new();
        for conj in conjuncts {
            if let Expr::Binary {
                op: BinaryOp::Eq,
                left,
                right,
            } = conj
            {
                let lt = expr_table(left, &source_schema, &owner)?;
                let rt = expr_table(right, &source_schema, &owner)?;
                match (lt, rt) {
                    (Some(0), Some(1)) => {
                        let kt = join_key_type(left, right, &source_schema)?;
                        key_pairs.push((left.as_ref().clone(), right.as_ref().clone(), kt));
                        continue;
                    }
                    (Some(1), Some(0)) => {
                        let kt = join_key_type(right, left, &source_schema)?;
                        key_pairs.push((right.as_ref().clone(), left.as_ref().clone(), kt));
                        continue;
                    }
                    _ => {}
                }
            }
            let t = infer_type(conj, &source_schema)?;
            if !t.is_numeric() {
                return Err(DbError::new(format!(
                    "JOIN ON condition must be numeric or boolean, got {}",
                    t.name()
                )));
            }
            residual.push(conj.clone());
        }
        if key_pairs.is_empty() {
            return Err(DbError::new(
                "Unsupported JOIN condition: ON must contain at least one equality between the two tables (hash join only)",
            ));
        }
        join_info = Some(JoinOnPlan {
            on_norm,
            key_pairs,
            residual,
        });
    }

    // ---- 6. Aggregate collection and rewriting ----
    let mut raw_aggs: Vec<RawAgg> = Vec::new();
    let mut select_exprs: Vec<Expr> = Vec::with_capacity(item_exprs.len());
    for e in &item_exprs {
        select_exprs.push(rewrite_aggregates(e, &mut raw_aggs)?);
    }
    let mut having_expr = match &having_expanded {
        Some(h) => Some(rewrite_aggregates(h, &mut raw_aggs)?),
        None => None,
    };
    let mut order_exprs: Vec<(Expr, SortDir)> = Vec::new();
    for (e, d) in &order_expanded {
        order_exprs.push((rewrite_aggregates(e, &mut raw_aggs)?, *d));
    }
    let active_agg = !raw_aggs.is_empty() || !group_by.is_empty();

    let mut specs: Vec<AggSpec> = Vec::new();
    let mut group_types: Vec<DataType> = Vec::new();
    let mut agg_schema: Vec<ColumnDef> = Vec::new();
    if active_agg {
        for g in &group_by {
            let t = infer_type(g, &source_schema)?;
            group_types.push(t);
            agg_schema.push(ColumnDef::new(key_name(group_types.len() - 1), t));
        }
        for raw in &raw_aggs {
            specs.push(build_agg_spec(raw, &source_schema)?);
        }
        for (j, spec) in specs.iter().enumerate() {
            agg_schema.push(ColumnDef::new(agg_name(j), spec.output_type));
        }
        for e in &mut select_exprs {
            *e = rewrite_group_refs(e, &group_by);
        }
        if let Some(h) = &mut having_expr {
            *h = rewrite_group_refs(h, &group_by);
        }
        for (e, _) in &mut order_exprs {
            *e = rewrite_group_refs(e, &group_by);
        }
        for e in &select_exprs {
            validate_post_agg(e, &agg_schema)?;
        }
        if let Some(h) = &having_expr {
            validate_post_agg(h, &agg_schema)?;
        }
        for (e, _) in &order_exprs {
            validate_post_agg(e, &agg_schema)?;
        }
    }

    // ---- 7. Output schema and validation of final expressions ----
    let check_schema: &[ColumnDef] = if active_agg { &agg_schema } else { &source_schema };
    let mut projections: Vec<Projection> = Vec::with_capacity(item_names.len());
    let mut result_schema: Vec<ColumnDef> = Vec::with_capacity(item_names.len());
    for (i, name) in item_names.iter().enumerate() {
        let dtype = infer_type(&select_exprs[i], check_schema)?;
        projections.push(Projection {
            name: name.clone(),
            expr: select_exprs[i].clone(),
            dtype,
        });
        result_schema.push(ColumnDef::new(name.clone(), dtype));
    }
    if let Some(h) = &having_expr {
        let t = infer_type(h, check_schema)?;
        if !t.is_numeric() {
            return Err(DbError::new(format!(
                "HAVING condition must be numeric or boolean, got {}",
                t.name()
            )));
        }
    }
    for (e, _) in &order_exprs {
        infer_type(e, check_schema)?;
    }

    let mut distinct_order: Vec<(usize, SortDir)> = Vec::new();
    if stmt.distinct {
        for (e, dir) in &order_exprs {
            match select_exprs.iter().position(|s| s == e) {
                Some(idx) => distinct_order.push((idx, *dir)),
                None => {
                    return Err(DbError::new(format!(
                        "For SELECT DISTINCT, ORDER BY expression '{}' must be present in the select list",
                        e.display_name()
                    )))
                }
            }
        }
    }

    // ---- 8. Column pruning: which source columns are actually needed ----
    let mut idents: Vec<(Option<String>, String)> = Vec::new();
    if let Some(w) = &where_norm {
        w.collect_idents(&mut idents);
    }
    if let Some(j) = &join_info {
        j.on_norm.collect_idents(&mut idents);
    }
    if active_agg {
        for g in &group_by {
            g.collect_idents(&mut idents);
        }
        for spec in &specs {
            if let Some(a) = &spec.arg {
                a.collect_idents(&mut idents);
            }
        }
    } else {
        for e in &select_exprs {
            e.collect_idents(&mut idents);
        }
        if let Some(h) = &having_expr {
            h.collect_idents(&mut idents);
        }
        for (e, _) in &order_exprs {
            e.collect_idents(&mut idents);
        }
    }
    let mut needed: Vec<Vec<bool>> = bindings
        .iter()
        .map(|b| vec![false; b.local_schema.len()])
        .collect();
    for (q, n) in &idents {
        let idx = find_column(&source_schema, q.as_deref(), n)?;
        let (ti, ci) = owner[idx];
        needed[ti][ci] = true;
    }
    let mut required_per_table: Vec<Vec<String>> = Vec::with_capacity(bindings.len());
    for (ti, b) in bindings.iter().enumerate() {
        let mut req: Vec<String> = Vec::new();
        for (ci, c) in b.local_schema.iter().enumerate() {
            if needed[ti][ci] {
                req.push(c.name.clone());
            }
        }
        required_per_table.push(req);
    }

    // ---- 9. Plan the scans ----
    let mut scan_plans: Vec<TableScanPlan> = Vec::with_capacity(bindings.len());
    for (ti, b) in bindings.iter().enumerate() {
        let table = db
            .table(&b.catalog)
            .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", b.display)))?;
        let hints = if bindings.len() == 1 {
            match &where_norm {
                Some(w) => extract_hints(w, &source_schema, &owner, ti, &b.local_schema),
                None => ScanHints::default(),
            }
        } else {
            ScanHints::default()
        };
        let task = table.plan_scan(&required_per_table[ti], &hints)?;
        scan_plans.push(TableScanPlan {
            table: b.catalog.clone(),
            display_name: b.display.clone(),
            alias: b.alias.clone(),
            engine_name: table.engine.kind_name(),
            required: required_per_table[ti].clone(),
            task,
            hints,
        });
    }

    let source = match bindings.len() {
        0 => SourcePlan::None,
        1 => SourcePlan::Table(scan_plans.remove(0)),
        _ => {
            let right = scan_plans.remove(1);
            let left = scan_plans.remove(0);
            let ji = join_info.ok_or_else(|| DbError::new("Internal error: JOIN clause missing"))?;
            SourcePlan::Join(Box::new(JoinPlan {
                left,
                right,
                key_pairs: ji.key_pairs,
                residual: ji.residual,
            }))
        }
    };

    // ---- 10. Pre-projection block schema ----
    let pre_schema: Vec<ColumnDef> = if active_agg {
        agg_schema
    } else {
        let mut out: Vec<ColumnDef> = Vec::new();
        for (ti, b) in bindings.iter().enumerate() {
            for (ci, c) in b.local_schema.iter().enumerate() {
                if needed[ti][ci] {
                    out.push(ColumnDef::new(
                        format!("{}.{}", b.alias, c.name),
                        c.dtype,
                    ));
                }
            }
        }
        out
    };

    Ok(SelectPlan {
        source,
        source_schema,
        pre_schema,
        where_expr: where_norm,
        aggregate: if active_agg {
            Some(AggPlan {
                group_exprs: group_by,
                group_types,
                aggs: specs,
            })
        } else {
            None
        },
        select: projections,
        having: having_expr,
        order_by: order_exprs,
        distinct_order,
        distinct: stmt.distinct,
        limit: stmt.limit,
        offset: stmt.offset,
        result_schema,
    })
}

fn join_key_type(left: &Expr, right: &Expr, schema: &[ColumnDef]) -> Result<DataType> {
    let lt = infer_type(left, schema)?;
    let rt = infer_type(right, schema)?;
    common_type(lt, rt).map_err(|_| {
        DbError::new(format!(
            "JOIN keys have incompatible types: {} and {}",
            lt.name(),
            rt.name()
        ))
    })
}

// ----------------------------------------------------------------------
// EXPLAIN rendering
// ----------------------------------------------------------------------

fn render_table_scan(scan: &TableScanPlan, indent: &str) -> Vec<String> {
    let mut out = Vec::new();
    out.push(format!(
        "{}ReadFrom{} ({})",
        indent, scan.engine_name, scan.display_name
    ));
    if scan.required.is_empty() {
        out.push(format!("{}  columns: (none; row count only)", indent));
    } else {
        out.push(format!("{}  columns: {}", indent, scan.required.join(", ")));
    }
    let st = &scan.task.stats;
    out.push(format!(
        "{}  parts: {} / {} selected, granules: {} / {} selected, rows_to_read: {} / {}",
        indent,
        st.selected_parts,
        st.total_parts,
        st.selected_granules,
        st.total_granules,
        st.read_rows,
        st.total_rows
    ));
    if !scan.hints.bounds.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        for b in &scan.hints.bounds {
            if let Some((v, inclusive)) = &b.lower {
                parts.push(format!(
                    "{}.{} {} {}",
                    scan.alias,
                    b.column,
                    if *inclusive { ">=" } else { ">" },
                    v.to_plain_string()
                ));
            }
            if let Some((v, inclusive)) = &b.upper {
                parts.push(format!(
                    "{}.{} {} {}",
                    scan.alias,
                    b.column,
                    if *inclusive { "<=" } else { "<" },
                    v.to_plain_string()
                ));
            }
        }
        out.push(format!("{}  predicate_bounds: {}", indent, parts.join(" AND ")));
    }
    out
}

/// Renders the query plan as text (for `EXPLAIN SELECT ...`).
pub fn render_plan(plan: &SelectPlan) -> String {
    let mut lines: Vec<String> = Vec::new();
    lines.push("ExpressionList".to_string());
    for p in &plan.select {
        lines.push(format!("  {}: {}", p.name, p.dtype.name()));
    }
    match &plan.source {
        SourcePlan::None => lines.push("ReadFromSingleRow".to_string()),
        SourcePlan::Table(scan) => lines.extend(render_table_scan(scan, "")),
        SourcePlan::Join(join) => {
            lines.push("HashJoin (INNER)".to_string());
            let pairs: Vec<String> = join
                .key_pairs
                .iter()
                .map(|(l, r, t)| {
                    format!("{} = {} ({})", l.display_name(), r.display_name(), t.name())
                })
                .collect();
            lines.push(format!("  keys: {}", pairs.join(", ")));
            if !join.residual.is_empty() {
                let rendered: Vec<String> = join
                    .residual
                    .iter()
                    .map(|e| e.display_name())
                    .collect();
                lines.push(format!("  residual: {}", rendered.join(" AND ")));
            }
            lines.extend(render_table_scan(&join.left, "  "));
            lines.extend(render_table_scan(&join.right, "  "));
        }
    }
    if let Some(w) = &plan.where_expr {
        lines.push(format!("Filter: {}", w.display_name()));
    }
    if let Some(agg) = &plan.aggregate {
        lines.push("Aggregating".to_string());
        if agg.group_exprs.is_empty() {
            lines.push("  group_by: (global)".to_string());
        } else {
            let keys: Vec<String> = agg.group_exprs.iter().map(|e| e.display_name()).collect();
            lines.push(format!("  group_by: {}", keys.join(", ")));
        }
        if agg.aggs.is_empty() {
            lines.push("  aggregates: (none)".to_string());
        } else {
            for spec in &agg.aggs {
                let arg = spec
                    .arg
                    .as_ref()
                    .map(|a| a.display_name())
                    .unwrap_or_else(|| "*".to_string());
                lines.push(format!(
                    "  {}({}) -> {}",
                    spec.func,
                    arg,
                    spec.output_type.name()
                ));
            }
        }
    }
    if let Some(h) = &plan.having {
        lines.push(format!("Having: {}", h.display_name()));
    }
    if !plan.order_by.is_empty() {
        let rendered: Vec<String> = plan
            .order_by
            .iter()
            .map(|(e, d)| {
                format!(
                    "{} {}",
                    e.display_name(),
                    if *d == SortDir::Desc { "DESC" } else { "ASC" }
                )
            })
            .collect();
        lines.push(format!("Sorting: {}", rendered.join(", ")));
    }
    if plan.distinct {
        lines.push("Distinct".to_string());
    }
    if plan.limit.is_some() || plan.offset > 0 {
        lines.push(format!(
            "Limit: {} offset {}",
            plan.limit
                .map(|l| l.to_string())
                .unwrap_or_else(|| "unlimited".to_string()),
            plan.offset
        ));
    }
    lines.join("\n")
}
