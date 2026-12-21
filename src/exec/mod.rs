//! Statement execution: SELECT planning/running, DDL, INSERT, EXPLAIN.

pub mod hints;
mod join;
pub mod plan;
pub mod runner;

use crate::block::{Block, ColumnDef};
use crate::column::Column;
use crate::error::{DbError, Result};
use crate::eval::eval_const;
use crate::result::{QueryResult, QueryStats, StatementResult};
use crate::sql::ast::*;
use crate::storage::Table;
use crate::types::{DataType, Value};
use crate::{resolve_table_name, Database};

pub use plan::{plan_select, render_plan, SelectPlan};

pub fn execute_statement(db: &mut Database, stmt: Statement) -> Result<StatementResult> {
    match stmt {
        Statement::Select(s) => {
            let plan = plan_select(db, &s)?;
            let result = runner::run_select(db, &plan, db.max_block_size)?;
            Ok(StatementResult::Query(result))
        }
        Statement::Explain(inner) => match *inner {
            Statement::Select(s) => {
                let plan = plan_select(db, &s)?;
                let text = render_plan(&plan);
                let rows: Vec<Vec<Value>> = text
                    .lines()
                    .map(|line| vec![Value::Str(line.to_string())])
                    .collect();
                Ok(StatementResult::Query(QueryResult {
                    schema: vec![ColumnDef::new("explain", DataType::String)],
                    rows,
                    stats: QueryStats::default(),
                }))
            }
            _ => Err(DbError::new(
                "EXPLAIN is only supported for SELECT statements",
            )),
        },
        Statement::CreateTable(c) => execute_create_table(db, c),
        Statement::Insert(i) => execute_insert(db, i),
        Statement::DropTable { if_exists, name } => {
            let catalog = resolve_table_name(&name)?;
            if db.table(&catalog).is_none() {
                if if_exists {
                    return Ok(StatementResult::DropTable {
                        table: catalog,
                        existed: false,
                    });
                }
                return Err(DbError::new(format!("Table {} doesn't exist", name)));
            }
            db.remove_table(&catalog);
            Ok(StatementResult::DropTable {
                table: catalog,
                existed: true,
            })
        }
        Statement::ShowTables => {
            let rows: Vec<Vec<Value>> = db
                .table_names()
                .into_iter()
                .map(|n| vec![Value::Str(n)])
                .collect();
            Ok(StatementResult::Query(QueryResult {
                schema: vec![ColumnDef::new("name", DataType::String)],
                rows,
                stats: QueryStats::default(),
            }))
        }
        Statement::DescribeTable { name } => {
            let catalog = resolve_table_name(&name)?;
            let table = db
                .table(&catalog)
                .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", name)))?;
            let rows: Vec<Vec<Value>> = table
                .schema
                .iter()
                .map(|c| vec![Value::Str(c.name.clone()), Value::Str(c.dtype.name().to_string())])
                .collect();
            Ok(StatementResult::Query(QueryResult {
                schema: vec![
                    ColumnDef::new("name", DataType::String),
                    ColumnDef::new("type", DataType::String),
                ],
                rows,
                stats: QueryStats::default(),
            }))
        }
        Statement::Optimize { name, final_flag } => {
            let _ = final_flag;
            let catalog = resolve_table_name(&name)?;
            let table = db
                .table_mut(&catalog)
                .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", name)))?;
            let outcome = table.optimize()?;
            Ok(StatementResult::Optimize {
                table: catalog,
                outcome,
            })
        }
    }
}

fn execute_create_table(db: &mut Database, stmt: CreateTableStmt) -> Result<StatementResult> {
    let catalog = resolve_table_name(&stmt.name)?;
    if db.table(&catalog).is_some() {
        if stmt.if_not_exists {
            return Ok(StatementResult::CreateTable {
                table: catalog,
                created: false,
            });
        }
        return Err(DbError::new(format!("Table {} already exists", stmt.name)));
    }
    let columns: Vec<ColumnDef> = stmt
        .columns
        .iter()
        .map(|c| ColumnDef::new(c.name.clone(), c.dtype))
        .collect();
    let table = Table::create(&catalog, columns, &stmt.engine)?;
    db.add_table(table);
    Ok(StatementResult::CreateTable {
        table: catalog,
        created: true,
    })
}

fn execute_insert(db: &mut Database, stmt: InsertStmt) -> Result<StatementResult> {
    let catalog = resolve_table_name(&stmt.table)?;
    let block = match &stmt.source {
        InsertSource::Values(rows) => {
            let table = db
                .table(&catalog)
                .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", stmt.table)))?;
            build_values_block(table, stmt.columns.as_ref(), rows)?
        }
        InsertSource::Select(select) => {
            let plan = plan_select(db, select)?;
            let qr = runner::run_select(db, &plan, db.max_block_size)?;
            let table = db
                .table(&catalog)
                .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", stmt.table)))?;
            build_select_block(table, stmt.columns.as_ref(), &qr)?
        }
    };
    let table = db
        .table_mut(&catalog)
        .ok_or_else(|| DbError::new(format!("Table {} doesn't exist", stmt.table)))?;
    let rows = table.insert_block(block)?;
    Ok(StatementResult::Insert {
        table: catalog,
        rows,
    })
}

/// Maps INSERT target columns to table schema indices (positional when no
/// column list is given).
fn target_mapping(table: &Table, columns: Option<&Vec<String>>) -> Result<Vec<usize>> {
    match columns {
        Some(cols) => {
            let mut mapping = Vec::with_capacity(cols.len());
            for (i, name) in cols.iter().enumerate() {
                if cols[..i].iter().any(|prev| prev == name) {
                    return Err(DbError::new(format!(
                        "Duplicate column '{}' in INSERT column list",
                        name
                    )));
                }
                let idx = table
                    .schema
                    .iter()
                    .position(|c| &c.name == name)
                    .ok_or_else(|| {
                        DbError::new(format!(
                            "Unknown column '{}' in table '{}'",
                            name, table.name
                        ))
                    })?;
                mapping.push(idx);
            }
            Ok(mapping)
        }
        None => Ok((0..table.schema.len()).collect()),
    }
}

fn fill_defaults(
    cols: &mut [Column],
    mapping: &[usize],
    schema: &[ColumnDef],
    rows: usize,
) -> Result<()> {
    for (ci, col) in cols.iter_mut().enumerate() {
        if !mapping.contains(&ci) {
            let default = schema[ci].dtype.default_value();
            for _ in 0..rows {
                col.push(&default)?;
            }
        }
    }
    Ok(())
}

fn build_values_block(table: &Table, columns: Option<&Vec<String>>, rows: &[Vec<Expr>]) -> Result<Block> {
    let mapping = target_mapping(table, columns)?;
    let mut cols: Vec<Column> = table.schema.iter().map(|c| Column::empty(c.dtype)).collect();
    for (ri, row) in rows.iter().enumerate() {
        if row.len() != mapping.len() {
            return Err(DbError::new(format!(
                "INSERT INTO {}: row {} has {} values, expected {}",
                table.name,
                ri + 1,
                row.len(),
                mapping.len()
            )));
        }
        for (j, expr) in row.iter().enumerate() {
            let target = mapping[j];
            let value = eval_const(expr).map_err(|e| {
                DbError::new(format!(
                    "INSERT INTO {}: row {}: {}",
                    table.name,
                    ri + 1,
                    e
                ))
            })?;
            cols[target].push(&value).map_err(|e| {
                DbError::new(format!(
                    "INSERT INTO {}: row {} column '{}': {}",
                    table.name,
                    ri + 1,
                    table.schema[target].name,
                    e
                ))
            })?;
        }
    }
    fill_defaults(&mut cols, &mapping, &table.schema, rows.len())?;
    Block::from_columns(table.column_names(), cols)
}

fn build_select_block(table: &Table, columns: Option<&Vec<String>>, qr: &QueryResult) -> Result<Block> {
    let mapping = target_mapping(table, columns)?;
    if mapping.len() != qr.schema.len() {
        return Err(DbError::new(format!(
            "INSERT INTO {} SELECT: expected {} result columns, got {}",
            table.name,
            mapping.len(),
            qr.schema.len()
        )));
    }
    let rows = qr.rows.len();
    let mut cols: Vec<Column> = table.schema.iter().map(|c| Column::empty(c.dtype)).collect();
    for (j, &target) in mapping.iter().enumerate() {
        let dtype = table.schema[target].dtype;
        let values: Vec<Value> = qr.rows.iter().map(|row| row[j].clone()).collect();
        cols[target] = Column::from_values(dtype, &values).map_err(|e| {
            DbError::new(format!(
                "INSERT INTO {} SELECT: column '{}': {}",
                table.name,
                table.schema[target].name,
                e
            ))
        })?;
    }
    fill_defaults(&mut cols, &mapping, &table.schema, rows)?;
    Block::from_columns(table.column_names(), cols)
}
