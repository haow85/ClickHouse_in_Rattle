//! Vectorised expression type inference and evaluation.

use crate::block::{find_column, Block, ColumnDef};
use crate::column::{ArithOp, CmpOp, Column};
use crate::error::{DbError, Result};
use crate::functions::{eval_scalar, infer_scalar_type, is_aggregate, like_match};
use crate::sql::ast::{BinaryOp, Expr, UnaryOp};
use crate::types::{DataType, Value};

fn promote_arithmetic(left: DataType, right: DataType, op: BinaryOp) -> Result<DataType> {
    if !left.is_numeric() || !right.is_numeric() {
        return Err(DbError::new(format!(
            "Illegal types {} and {} for operator {}",
            left.name(),
            right.name(),
            op.symbol()
        )));
    }
    if op == BinaryOp::Div || left.is_float() || right.is_float() {
        Ok(DataType::Float64)
    } else if left.is_signed_int() || right.is_signed_int() {
        Ok(DataType::Int64)
    } else {
        Ok(DataType::UInt64)
    }
}

fn check_comparable(left: DataType, right: DataType, op: BinaryOp) -> Result<()> {
    if left == DataType::String || right == DataType::String {
        if left != right {
            return Err(DbError::new(format!(
                "Cannot compare values of types {} and {} with {}",
                left.name(),
                right.name(),
                op.symbol()
            )));
        }
    }
    Ok(())
}

/// Statically infers the result type of an expression against a schema,
/// validating identifiers and function calls along the way.
pub fn infer_type(expr: &Expr, schema: &[ColumnDef]) -> Result<DataType> {
    match expr {
        Expr::Ident { qualifier, name } => {
            let idx = find_column(schema, qualifier.as_deref(), name)?;
            Ok(schema[idx].dtype)
        }
        Expr::Literal(v) => Ok(v.natural_dtype()),
        Expr::Star { .. } => Err(DbError::new("Unexpected '*' in expression")),
        Expr::Cast { expr, dtype } => {
            infer_type(expr, schema)?;
            Ok(*dtype)
        }
        Expr::Unary { op, expr } => {
            let t = infer_type(expr, schema)?;
            match op {
                UnaryOp::Not => {
                    if !t.is_numeric() {
                        return Err(DbError::new(format!(
                            "Illegal type {} of argument for NOT",
                            t.name()
                        )));
                    }
                    Ok(DataType::UInt8)
                }
                UnaryOp::Neg => {
                    if !t.is_numeric() {
                        return Err(DbError::new(format!(
                            "Illegal type {} of argument for unary minus",
                            t.name()
                        )));
                    }
                    if t.is_float() {
                        Ok(DataType::Float64)
                    } else {
                        Ok(DataType::Int64)
                    }
                }
            }
        }
        Expr::Binary { op, left, right } => {
            let lt = infer_type(left, schema)?;
            let rt = infer_type(right, schema)?;
            match op {
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Mod => {
                    promote_arithmetic(lt, rt, *op)
                }
                BinaryOp::Div => {
                    if !lt.is_numeric() || !rt.is_numeric() {
                        return Err(DbError::new(format!(
                            "Illegal types {} and {} for operator /",
                            lt.name(),
                            rt.name()
                        )));
                    }
                    Ok(DataType::Float64)
                }
                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge => {
                    check_comparable(lt, rt, *op)?;
                    Ok(DataType::UInt8)
                }
                BinaryOp::Like => {
                    if lt != DataType::String || rt != DataType::String {
                        return Err(DbError::new(format!(
                            "LIKE requires String operands, got {} and {}",
                            lt.name(),
                            rt.name()
                        )));
                    }
                    Ok(DataType::UInt8)
                }
                BinaryOp::And | BinaryOp::Or => {
                    if !lt.is_numeric() || !rt.is_numeric() {
                        return Err(DbError::new(format!(
                            "Illegal types {} and {} for logical operator {}",
                            lt.name(),
                            rt.name(),
                            op.symbol()
                        )));
                    }
                    Ok(DataType::UInt8)
                }
            }
        }
        Expr::Call { name, args, .. } => {
            if is_aggregate(name) {
                return Err(DbError::new(format!(
                    "Aggregate function {} cannot be used in this context",
                    name
                )));
            }
            let mut arg_types = Vec::with_capacity(args.len());
            for a in args {
                arg_types.push(infer_type(a, schema)?);
            }
            infer_scalar_type(name, &arg_types)
        }
    }
}

/// Evaluates an expression over a whole block, producing a column with
/// `block.num_rows` rows.
pub fn eval_expr(expr: &Expr, block: &Block) -> Result<Column> {
    match expr {
        Expr::Ident { qualifier, name } => {
            let schema = block.schema();
            let idx = find_column(&schema, qualifier.as_deref(), name)?;
            Ok(block.columns[idx].clone())
        }
        Expr::Literal(v) => Ok(Column::repeat(v, block.num_rows)),
        Expr::Star { .. } => Err(DbError::new("Unexpected '*' in expression")),
        Expr::Cast { expr, dtype } => eval_expr(expr, block)?.cast(*dtype),
        Expr::Unary { op, expr } => {
            let col = eval_expr(expr, block)?;
            match op {
                UnaryOp::Neg => col.neg(),
                UnaryOp::Not => col.not(),
            }
        }
        Expr::Binary { op, left, right } => {
            let a = eval_expr(left, block)?;
            let b = eval_expr(right, block)?;
            match op {
                BinaryOp::And | BinaryOp::Or => {
                    let ma = a.truthy()?;
                    let mb = b.truthy()?;
                    let is_and = *op == BinaryOp::And;
                    Ok(Column::UInt8(
                        ma.iter()
                            .zip(mb.iter())
                            .map(|(x, y)| {
                                if is_and {
                                    (*x && *y) as u8
                                } else {
                                    (*x || *y) as u8
                                }
                            })
                            .collect(),
                    ))
                }
                BinaryOp::Like => {
                    let s = match &a {
                        Column::String(v) => v,
                        other => {
                            return Err(DbError::new(format!(
                                "LIKE requires String operands, got {}",
                                other.dtype().name()
                            )))
                        }
                    };
                    let p = match &b {
                        Column::String(v) => v,
                        other => {
                            return Err(DbError::new(format!(
                                "LIKE requires String operands, got {}",
                                other.dtype().name()
                            )))
                        }
                    };
                    let mut out = Vec::with_capacity(block.num_rows);
                    for i in 0..block.num_rows {
                        out.push(like_match(&s[i], &p[i]) as u8);
                    }
                    Ok(Column::UInt8(out))
                }
                BinaryOp::Eq => a.compare(&b, CmpOp::Eq),
                BinaryOp::Ne => a.compare(&b, CmpOp::Ne),
                BinaryOp::Lt => a.compare(&b, CmpOp::Lt),
                BinaryOp::Le => a.compare(&b, CmpOp::Le),
                BinaryOp::Gt => a.compare(&b, CmpOp::Gt),
                BinaryOp::Ge => a.compare(&b, CmpOp::Ge),
                BinaryOp::Add => a.binary_arith(ArithOp::Add, &b),
                BinaryOp::Sub => a.binary_arith(ArithOp::Sub, &b),
                BinaryOp::Mul => a.binary_arith(ArithOp::Mul, &b),
                BinaryOp::Div => a.binary_arith(ArithOp::Div, &b),
                BinaryOp::Mod => a.binary_arith(ArithOp::Mod, &b),
            }
        }
        Expr::Call {
            name,
            args,
            distinct,
        } => {
            if is_aggregate(name) {
                return Err(DbError::new(format!(
                    "Aggregate function {} used outside of an aggregation context",
                    name
                )));
            }
            if *distinct {
                return Err(DbError::new(format!(
                    "DISTINCT is only supported inside count(DISTINCT ...), not in {}()",
                    name
                )));
            }
            let mut cols = Vec::with_capacity(args.len());
            for a in args {
                cols.push(eval_expr(a, block)?);
            }
            eval_scalar(name, &cols, block.num_rows)
        }
    }
}

/// Evaluates a constant expression (no column references) on a one-row empty
/// block. Used for INSERT ... VALUES and predicate-hint extraction.
pub fn eval_const(expr: &Expr) -> Result<Value> {
    if expr.has_idents() {
        return Err(DbError::new(format!(
            "Expression '{}' is not constant",
            expr.display_name()
        )));
    }
    let block = Block::empty_with_rows(1);
    let col = eval_expr(expr, &block)?;
    if col.len() != 1 {
        return Err(DbError::new("Constant expression did not produce one value"));
    }
    Ok(col.get(0))
}
