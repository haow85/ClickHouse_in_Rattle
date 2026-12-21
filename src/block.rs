//! Column-oriented blocks: ClickHouse's unit of data transfer between query
//! pipeline stages.

use crate::column::Column;
use crate::error::{DbError, Result};
use crate::types::{DataType, Value};

/// Name + type of one column in a schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub dtype: DataType,
}

impl ColumnDef {
    pub fn new(name: impl Into<String>, dtype: DataType) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            dtype,
        }
    }
}

/// A batch of rows stored column by column. `num_rows` is stored separately so
/// a block may carry zero columns while still representing rows (for example
/// `SELECT count() FROM t` scans row counts without reading any column).
#[derive(Clone, Debug)]
pub struct Block {
    pub num_rows: usize,
    pub names: Vec<String>,
    pub columns: Vec<Column>,
}

impl Block {
    /// Block with zero columns and zero rows.
    pub fn empty() -> Block {
        Block {
            num_rows: 0,
            names: Vec::new(),
            columns: Vec::new(),
        }
    }

    /// Block with zero columns but `num_rows` rows.
    pub fn empty_with_rows(num_rows: usize) -> Block {
        Block {
            num_rows,
            names: Vec::new(),
            columns: Vec::new(),
        }
    }

    /// Block built from named columns; all columns must have the same length.
    pub fn from_columns(names: Vec<String>, columns: Vec<Column>) -> Result<Block> {
        if names.len() != columns.len() {
            return Err(DbError::new(
                "Block column name count does not match column count",
            ));
        }
        let num_rows = columns.first().map(|c| c.len()).unwrap_or(0);
        if columns.iter().any(|c| c.len() != num_rows) {
            return Err(DbError::new("Block columns have different lengths"));
        }
        Ok(Block {
            num_rows,
            names,
            columns,
        })
    }

    /// Block with an explicit row count and zero or more columns whose length
    /// must equal `num_rows`.
    pub fn with_rows(num_rows: usize, names: Vec<String>, columns: Vec<Column>) -> Result<Block> {
        if names.len() != columns.len() {
            return Err(DbError::new(
                "Block column name count does not match column count",
            ));
        }
        if columns.iter().any(|c| c.len() != num_rows) {
            return Err(DbError::new(format!(
                "Block columns must all have {} rows",
                num_rows
            )));
        }
        Ok(Block {
            num_rows,
            names,
            columns,
        })
    }

    /// Empty block with the given schema (0 rows, one empty typed column per
    /// schema entry).
    pub fn empty_with_schema(schema: &[ColumnDef]) -> Block {
        Block {
            num_rows: 0,
            names: schema.iter().map(|c| c.name.clone()).collect(),
            columns: schema.iter().map(|c| Column::empty(c.dtype)).collect(),
        }
    }

    pub fn num_columns(&self) -> usize {
        self.columns.len()
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n == name)
    }

    pub fn column(&self, name: &str) -> Option<&Column> {
        self.column_index(name).map(|i| &self.columns[i])
    }

    pub fn schema(&self) -> Vec<ColumnDef> {
        self.names
            .iter()
            .zip(self.columns.iter())
            .map(|(n, c)| ColumnDef::new(n.clone(), c.dtype()))
            .collect()
    }

    pub fn row(&self, row: usize) -> Vec<Value> {
        self.columns.iter().map(|c| c.get(row)).collect()
    }

    pub fn filter(&self, mask: &[bool]) -> Block {
        let num_rows = mask.iter().filter(|k| **k).count();
        Block {
            num_rows,
            names: self.names.clone(),
            columns: self.columns.iter().map(|c| c.filter(mask)).collect(),
        }
    }

    pub fn take(&self, indices: &[usize]) -> Block {
        Block {
            num_rows: indices.len(),
            names: self.names.clone(),
            columns: self.columns.iter().map(|c| c.take(indices)).collect(),
        }
    }

    /// Contiguous row slice `[start, start + len)`.
    pub fn slice(&self, start: usize, len: usize) -> Block {
        Block {
            num_rows: len,
            names: self.names.clone(),
            columns: self.columns.iter().map(|c| c.slice(start, len)).collect(),
        }
    }

    /// Selects columns by index, keeping their order.
    pub fn select_columns(&self, indices: &[usize]) -> Block {
        Block {
            num_rows: self.num_rows,
            names: indices.iter().map(|&i| self.names[i].clone()).collect(),
            columns: indices.iter().map(|&i| self.columns[i].clone()).collect(),
        }
    }

    /// Renames every column with `f` while keeping data untouched.
    pub fn rename_columns(&self, f: impl Fn(&str) -> String) -> Block {
        Block {
            num_rows: self.num_rows,
            names: self.names.iter().map(|n| f(n)).collect(),
            columns: self.columns.clone(),
        }
    }

    /// Concatenates blocks vertically. All blocks must have identical column
    /// names and types.
    pub fn concat(blocks: &[Block]) -> Result<Block> {
        if blocks.is_empty() {
            return Ok(Block::empty());
        }
        let first = &blocks[0];
        let mut num_rows = first.num_rows;
        let mut columns = first.columns.clone();
        for block in &blocks[1..] {
            if block.names != first.names {
                return Err(DbError::new(
                    "Cannot concatenate blocks with different column layouts",
                ));
            }
            num_rows += block.num_rows;
            for (dst, src) in columns.iter_mut().zip(block.columns.iter()) {
                *dst = dst.concat(src)?;
            }
        }
        Ok(Block {
            num_rows,
            names: first.names.clone(),
            columns,
        })
    }
}

/// Resolves a possibly qualified identifier against a schema.
///
/// * Qualified lookups match the exact flattened name `qualifier.column`
///   (query stages operated on joined inputs use flattened names).
/// * Unqualified lookups first try an exact match (internal placeholder names,
///   unqualified schemas), then fall back to matching the suffix `.column`
///   when exactly one column carries that suffix; more than one match is an
///   ambiguity error, mirroring ClickHouse.
pub fn find_column(schema: &[ColumnDef], qualifier: Option<&str>, name: &str) -> Result<usize> {
    match qualifier {
        Some(q) => {
            let full = format!("{}.{}", q, name);
            schema
                .iter()
                .position(|c| c.name == full)
                .ok_or_else(|| DbError::new(format!("Unknown identifier '{}'", full)))
        }
        None => {
            if let Some(i) = schema.iter().position(|c| c.name == name) {
                return Ok(i);
            }
            let matches: Vec<usize> = schema
                .iter()
                .enumerate()
                .filter(|(_, c)| c.name.rsplit('.').next() == Some(name))
                .map(|(i, _)| i)
                .collect();
            match matches.len() {
                0 => Err(DbError::new(format!("Unknown identifier '{}'", name))),
                1 => Ok(matches[0]),
                _ => Err(DbError::new(format!("Ambiguous identifier '{}'", name))),
            }
        }
    }
}
