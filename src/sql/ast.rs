//! Abstract syntax tree for the supported ClickHouse SQL dialect.

use crate::functions::is_aggregate;
use crate::types::{DataType, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Like,
}

impl BinaryOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Eq => "=",
            BinaryOp::Ne => "!=",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::And => "AND",
            BinaryOp::Or => "OR",
            BinaryOp::Like => "LIKE",
        }
    }

    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::Like
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Ident {
        qualifier: Option<String>,
        name: String,
    },
    /// `*` or `qualifier.*`; valid in select lists and as `count(*)`.
    Star {
        qualifier: Option<String>,
    },
    Literal(Value),
    Call {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
    },
    Cast {
        expr: Box<Expr>,
        dtype: DataType,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
}

impl Expr {
    pub fn ident(name: &str) -> Expr {
        Expr::Ident {
            qualifier: None,
            name: name.to_string(),
        }
    }

    pub fn literal_uint(v: u64) -> Expr {
        Expr::Literal(Value::UInt(v))
    }

    /// Column header ClickHouse would derive for an unaliased expression
    /// (simplified: no function overloading suffixes).
    pub fn display_name(&self) -> String {
        match self {
            Expr::Ident { name, .. } => name.clone(),
            Expr::Star { qualifier: Some(q) } => format!("{}.*", q),
            Expr::Star { qualifier: None } => "*".to_string(),
            Expr::Literal(v) => match v {
                Value::Str(s) => format!("'{}'", s),
                other => other.to_plain_string(),
            },
            Expr::Call { name, args, .. } => {
                if args.len() == 1 && matches!(args[0], Expr::Star { .. }) {
                    format!("{}()", name)
                } else {
                    let rendered: Vec<String> =
                        args.iter().map(|a| a.display_name()).collect();
                    format!("{}({})", name, rendered.join(", "))
                }
            }
            Expr::Cast { expr, dtype } => {
                format!("CAST({} AS {})", expr.display_name(), dtype.name())
            }
            Expr::Unary { op, expr } => match op {
                UnaryOp::Neg => format!("-{}", expr.display_name()),
                UnaryOp::Not => format!("not({})", expr.display_name()),
            },
            Expr::Binary { op, left, right } => format!(
                "{} {} {}",
                left.display_name(),
                op.symbol(),
                right.display_name()
            ),
        }
    }

    /// Appends every identifier reference (qualifier + column name) in the
    /// expression tree to `out`.
    pub fn collect_idents(&self, out: &mut Vec<(Option<String>, String)>) {
        match self {
            Expr::Ident { qualifier, name } => out.push((qualifier.clone(), name.clone())),
            Expr::Star { .. } | Expr::Literal(_) => {}
            Expr::Call { args, .. } => {
                for a in args {
                    a.collect_idents(out);
                }
            }
            Expr::Cast { expr, .. } => expr.collect_idents(out),
            Expr::Unary { expr, .. } => expr.collect_idents(out),
            Expr::Binary { left, right, .. } => {
                left.collect_idents(out);
                right.collect_idents(out);
            }
        }
    }

    pub fn has_idents(&self) -> bool {
        let mut idents = Vec::new();
        self.collect_idents(&mut idents);
        !idents.is_empty()
    }

    /// True when the expression tree contains an aggregate function call.
    pub fn contains_aggregate(&self) -> bool {
        match self {
            Expr::Call { name, .. } if is_aggregate(name) => true,
            Expr::Call { args, .. } => args.iter().any(|a| a.contains_aggregate()),
            Expr::Cast { expr, .. } | Expr::Unary { expr, .. } => expr.contains_aggregate(),
            Expr::Binary { left, right, .. } => {
                left.contains_aggregate() || right.contains_aggregate()
            }
            Expr::Ident { .. } | Expr::Star { .. } | Expr::Literal(_) => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SelectItem {
    pub expr: Expr,
    pub alias: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TableRef {
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Clone, Debug)]
pub struct JoinClause {
    pub table: TableRef,
    pub on: Expr,
}

#[derive(Clone, Debug)]
pub struct OrderByExpr {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Clone, Debug)]
pub struct SelectStmt {
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub from: Option<TableRef>,
    pub join: Option<JoinClause>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<usize>,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Select(Box<SelectStmt>),
}

#[derive(Clone, Debug)]
pub struct InsertStmt {
    pub table: String,
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
}

#[derive(Clone, Debug)]
pub struct ColumnDefAst {
    pub name: String,
    pub dtype: DataType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineKindAst {
    Memory,
    MergeTree,
}

#[derive(Clone, Debug)]
pub struct EngineSpec {
    pub kind: EngineKindAst,
    /// `None` when the clause is absent, `Some(vec![])` for `ORDER BY tuple()`.
    pub order_by: Option<Vec<String>>,
    pub settings: Vec<(String, u64)>,
}

#[derive(Clone, Debug)]
pub struct CreateTableStmt {
    pub if_not_exists: bool,
    pub name: String,
    pub columns: Vec<ColumnDefAst>,
    pub engine: EngineSpec,
}

#[derive(Clone, Debug)]
pub enum Statement {
    Select(SelectStmt),
    Insert(InsertStmt),
    CreateTable(CreateTableStmt),
    DropTable {
        if_exists: bool,
        name: String,
    },
    ShowTables,
    DescribeTable {
        name: String,
    },
    Explain(Box<Statement>),
    Optimize {
        name: String,
        final_flag: bool,
    },
}
