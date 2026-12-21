//! Recursive-descent parser for the ClickHouse SQL subset.

use crate::error::{DbError, Result};
use crate::sql::ast::*;
use crate::sql::lexer::{tokenize, Token};
use crate::types::{DataType, Value};

/// Parses exactly one statement (trailing semicolons are allowed).
pub fn parse_statement(sql: &str) -> Result<Statement> {
    let mut stmts = parse_statements(sql)?;
    if stmts.is_empty() {
        return Err(DbError::new("Empty query"));
    }
    if stmts.len() > 1 {
        return Err(DbError::new(
            "Expected a single statement, found multiple statements separated by ';'",
        ));
    }
    Ok(stmts.remove(0))
}

/// Parses a semicolon-separated script into a list of statements.
pub fn parse_statements(sql: &str) -> Result<Vec<Statement>> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser { tokens, pos: 0 };
    let mut out = Vec::new();
    loop {
        while parser.eat(&Token::Semicolon) {}
        if parser.at_end() {
            break;
        }
        out.push(parser.parse_one()?);
        if !parser.at_end() && !parser.eat(&Token::Semicolon) {
            return Err(DbError::new(format!(
                "Unexpected {} after statement",
                parser.peek().describe()
            )));
        }
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

fn is_clause_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "from"
            | "where"
            | "group"
            | "having"
            | "order"
            | "limit"
            | "offset"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "full"
            | "cross"
            | "on"
            | "union"
            | "settings"
            | "format"
            | "into"
            | "values"
            | "final"
            | "asc"
            | "desc"
            | "by"
            | "as"
            | "and"
            | "or"
            | "not"
            | "select"
            | "prewhere"
            | "with"
            | "window"
            | "qualify"
    )
}

fn is_reserved_keyword(lower: &str) -> bool {
    matches!(
        lower,
        "select"
            | "from"
            | "where"
            | "group"
            | "by"
            | "having"
            | "order"
            | "limit"
            | "offset"
            | "join"
            | "on"
            | "and"
            | "or"
            | "not"
            | "as"
            | "union"
            | "settings"
            | "into"
            | "values"
            | "asc"
            | "desc"
            | "final"
    )
}

fn parse_number_value(raw: &str) -> Result<Value> {
    if raw.contains('.') || raw.contains('e') || raw.contains('E') {
        let f: f64 = raw
            .parse()
            .map_err(|_| DbError::new(format!("Invalid numeric literal '{}'", raw)))?;
        Ok(Value::Float(f))
    } else {
        match raw.parse::<u64>() {
            Ok(u) => Ok(Value::UInt(u)),
            Err(_) => Err(DbError::new(format!(
                "Integer literal '{}' is out of range",
                raw
            ))),
        }
    }
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn advance(&mut self) -> Token {
        let tok = self.tokens[self.pos].clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn at_end(&self) -> bool {
        matches!(self.peek(), Token::Eof)
    }

    fn eat(&mut self, tok: &Token) -> bool {
        if self.peek() == tok {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, tok: &Token, what: &str) -> Result<()> {
        if self.eat(tok) {
            Ok(())
        } else {
            Err(DbError::new(format!(
                "Expected {}, found {}",
                what,
                self.peek().describe()
            )))
        }
    }

    fn is_kw(&self, word: &str) -> bool {
        match self.peek() {
            Token::Ident(s) => s.eq_ignore_ascii_case(word),
            _ => false,
        }
    }

    fn eat_kw(&mut self, word: &str) -> bool {
        if self.is_kw(word) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, word: &str) -> Result<()> {
        if self.eat_kw(word) {
            Ok(())
        } else {
            Err(DbError::new(format!(
                "Expected {}, found {}",
                word,
                self.peek().describe()
            )))
        }
    }

    fn parse_ident(&mut self, what: &str) -> Result<String> {
        match self.peek().clone() {
            Token::Ident(s) => {
                self.pos += 1;
                Ok(s)
            }
            other => Err(DbError::new(format!(
                "Expected {}, found {}",
                what,
                other.describe()
            ))),
        }
    }

    fn parse_table_name(&mut self) -> Result<String> {
        let first = self.parse_ident("table name")?;
        if self.eat(&Token::Dot) {
            let second = self.parse_ident("table name after '.'")?;
            if self.peek() == &Token::Dot {
                return Err(DbError::new(
                    "Three-part table names are not supported",
                ));
            }
            Ok(format!("{}.{}", first, second))
        } else {
            Ok(first)
        }
    }

    fn parse_type_name(&mut self) -> Result<DataType> {
        let name = self.parse_ident("data type name")?;
        if self.peek() == &Token::LParen {
            return Err(DbError::new(format!(
                "Parameterized data type '{}' is not supported",
                name
            )));
        }
        DataType::parse(&name)
    }

    fn parse_uint(&mut self, what: &str) -> Result<u64> {
        match self.peek().clone() {
            Token::Number(raw)
                if !raw.contains('.') && !raw.contains('e') && !raw.contains('E') =>
            {
                self.pos += 1;
                raw.parse::<u64>().map_err(|_| {
                    DbError::new(format!("Invalid {} value '{}'", what, raw))
                })
            }
            other => Err(DbError::new(format!(
                "Expected a non-negative integer for {}, found {}",
                what,
                other.describe()
            ))),
        }
    }

    fn parse_one(&mut self) -> Result<Statement> {
        if self.is_kw("SELECT") {
            Ok(Statement::Select(self.parse_select()?))
        } else if self.is_kw("INSERT") {
            Ok(Statement::Insert(self.parse_insert()?))
        } else if self.is_kw("CREATE") {
            Ok(Statement::CreateTable(self.parse_create_table()?))
        } else if self.is_kw("DROP") {
            self.parse_drop()
        } else if self.is_kw("SHOW") {
            self.parse_show()
        } else if self.is_kw("DESCRIBE") || self.is_kw("DESC") {
            self.parse_describe()
        } else if self.is_kw("EXPLAIN") {
            self.parse_explain()
        } else if self.is_kw("OPTIMIZE") {
            self.parse_optimize()
        } else {
            Err(DbError::new(format!(
                "Unsupported or invalid statement starting with {}",
                self.peek().describe()
            )))
        }
    }

    // ------------------------------------------------------------------
    // SELECT
    // ------------------------------------------------------------------

    fn parse_select(&mut self) -> Result<SelectStmt> {
        self.expect_kw("SELECT")?;
        let distinct = self.eat_kw("DISTINCT");
        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }

        let from = if self.eat_kw("FROM") {
            Some(self.parse_table_ref()?)
        } else {
            None
        };

        let mut join = None;
        if from.is_some() {
            if self.peek() == &Token::Comma {
                return Err(DbError::new(
                    "Comma-separated tables (implicit CROSS JOIN) are not supported; use INNER JOIN ... ON",
                ));
            }
            if self.is_kw("JOIN")
                || self.is_kw("INNER")
                || self.is_kw("LEFT")
                || self.is_kw("RIGHT")
                || self.is_kw("FULL")
                || self.is_kw("CROSS")
            {
                if self.eat_kw("INNER") {
                    self.expect_kw("JOIN")?;
                } else if self.eat_kw("JOIN") {
                    // plain JOIN is an INNER JOIN
                } else {
                    let word = match self.peek() {
                        Token::Ident(w) => w.clone(),
                        _ => String::new(),
                    };
                    return Err(DbError::new(format!(
                        "{} JOIN is not supported; only INNER JOIN is implemented",
                        word.to_ascii_uppercase()
                    )));
                }
                let table = self.parse_table_ref()?;
                self.expect_kw("ON")?;
                let on = self.parse_expr()?;
                if self.is_kw("JOIN")
                    || self.is_kw("INNER")
                    || self.is_kw("LEFT")
                    || self.is_kw("RIGHT")
                    || self.is_kw("FULL")
                    || self.is_kw("CROSS")
                {
                    return Err(DbError::new(
                        "Multiple JOINs are not supported; only one INNER JOIN is implemented",
                    ));
                }
                join = Some(JoinClause { table, on });
            }
        }

        let where_clause = if self.eat_kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let group_by = if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            self.parse_expr_list()?
        } else {
            Vec::new()
        };

        let having = if self.eat_kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.parse_expr()?;
                let desc = if self.eat_kw("DESC") {
                    true
                } else {
                    self.eat_kw("ASC");
                    false
                };
                order_by.push(OrderByExpr { expr, desc });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }

        let mut limit: Option<usize> = None;
        let mut offset: usize = 0;
        if self.eat_kw("LIMIT") {
            let first = self.parse_uint("LIMIT")?;
            if self.eat(&Token::Comma) {
                offset = first as usize;
                limit = Some(self.parse_uint("LIMIT")? as usize);
            } else {
                limit = Some(first as usize);
                if self.eat_kw("OFFSET") {
                    offset = self.parse_uint("OFFSET")? as usize;
                }
            }
        }

        Ok(SelectStmt {
            distinct,
            items,
            from,
            join,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        // Bare `*`
        if self.eat(&Token::Star) {
            return Ok(SelectItem {
                expr: Expr::Star { qualifier: None },
                alias: None,
            });
        }
        // Qualified `t.*`
        if let Token::Ident(name) = self.peek().clone() {
            if self.tokens.get(self.pos + 1) == Some(&Token::Dot)
                && self.tokens.get(self.pos + 2) == Some(&Token::Star)
            {
                self.pos += 3;
                return Ok(SelectItem {
                    expr: Expr::Star {
                        qualifier: Some(name),
                    },
                    alias: None,
                });
            }
        }
        let expr = self.parse_expr()?;
        let alias = if self.eat_kw("AS") {
            Some(self.parse_ident("alias after AS")?)
        } else if let Token::Ident(word) = self.peek() {
            if is_clause_keyword(word) {
                None
            } else {
                Some(self.parse_ident("alias")?)
            }
        } else {
            None
        };
        Ok(SelectItem { expr, alias })
    }

    fn parse_table_ref(&mut self) -> Result<TableRef> {
        let name = self.parse_table_name()?;
        let alias = if self.eat_kw("AS") {
            Some(self.parse_ident("table alias")?)
        } else if let Token::Ident(word) = self.peek() {
            if is_clause_keyword(word) || word.eq_ignore_ascii_case("final") {
                None
            } else {
                Some(self.parse_ident("table alias")?)
            }
        } else {
            None
        };
        Ok(TableRef { name, alias })
    }

    fn parse_expr_list(&mut self) -> Result<Vec<Expr>> {
        let mut out = Vec::new();
        loop {
            out.push(self.parse_expr()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // INSERT
    // ------------------------------------------------------------------

    fn parse_insert(&mut self) -> Result<InsertStmt> {
        self.expect_kw("INSERT")?;
        self.expect_kw("INTO")?;
        let table = self.parse_table_name()?;
        let columns = if self.eat(&Token::LParen) {
            let mut cols = Vec::new();
            loop {
                cols.push(self.parse_ident("column name")?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen, ")")?;
            Some(cols)
        } else {
            None
        };
        let source = if self.eat_kw("VALUES") {
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen, "'(' to start a VALUES tuple")?;
                if self.peek() == &Token::RParen {
                    return Err(DbError::new("Empty VALUES tuple"));
                }
                let mut row = Vec::new();
                loop {
                    row.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen, "')' to close a VALUES tuple")?;
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        } else if self.is_kw("SELECT") {
            InsertSource::Select(Box::new(self.parse_select()?))
        } else {
            return Err(DbError::new(format!(
                "Expected VALUES or SELECT in INSERT, found {}",
                self.peek().describe()
            )));
        };
        Ok(InsertStmt {
            table,
            columns,
            source,
        })
    }

    // ------------------------------------------------------------------
    // DDL / utility statements
    // ------------------------------------------------------------------

    fn parse_create_table(&mut self) -> Result<CreateTableStmt> {
        self.expect_kw("CREATE")?;
        self.expect_kw("TABLE")?;
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_table_name()?;
        self.expect(&Token::LParen, "'(' before column list")?;
        if self.peek() == &Token::RParen {
            return Err(DbError::new("Table must have at least one column"));
        }
        let mut columns = Vec::new();
        loop {
            let col_name = self.parse_ident("column name")?;
            let dtype = self.parse_type_name()?;
            columns.push(ColumnDefAst {
                name: col_name,
                dtype,
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen, "')' after column list")?;

        self.expect_kw("ENGINE")?;
        if !self.eat(&Token::Eq) {
            return Err(DbError::new(format!(
                "Expected '=' after ENGINE, found {}",
                self.peek().describe()
            )));
        }
        let engine_name = self.parse_ident("engine name")?;
        if self.eat(&Token::LParen) {
            if !self.eat(&Token::RParen) {
                return Err(DbError::new(format!(
                    "Engine parameters are not supported (ENGINE = {}())",
                    engine_name
                )));
            }
        }
        let kind = match engine_name.to_ascii_lowercase().as_str() {
            "memory" => EngineKindAst::Memory,
            "mergetree" => EngineKindAst::MergeTree,
            _ => {
                return Err(DbError::new(format!(
                    "Unsupported table engine '{}' (supported engines: Memory, MergeTree)",
                    engine_name
                )))
            }
        };

        let order_by = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            Some(self.parse_order_by_columns()?)
        } else {
            None
        };

        let mut settings = Vec::new();
        if self.eat_kw("SETTINGS") {
            loop {
                let key = self.parse_ident("setting name")?;
                if !self.eat(&Token::Eq) {
                    return Err(DbError::new(format!(
                        "Expected '=' after setting '{}', found {}",
                        key,
                        self.peek().describe()
                    )));
                }
                let value = self.parse_uint("setting value")?;
                settings.push((key, value));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }

        if !self.at_end() && self.peek() != &Token::Semicolon {
            return Err(DbError::new(format!(
                "Unsupported clause starting at {} in CREATE TABLE",
                self.peek().describe()
            )));
        }

        Ok(CreateTableStmt {
            if_not_exists,
            name,
            columns,
            engine: EngineSpec {
                kind,
                order_by,
                settings,
            },
        })
    }

    fn reject_order_by_expression(&self) -> Result<()> {
        if matches!(
            self.peek(),
            Token::LParen
                | Token::Plus
                | Token::Minus
                | Token::Star
                | Token::Slash
                | Token::Percent
        ) {
            return Err(DbError::new(
                "ORDER BY expressions are not supported in MergeTree; use plain column names",
            ));
        }
        Ok(())
    }

    fn parse_order_by_columns(&mut self) -> Result<Vec<String>> {
        if self.eat(&Token::LParen) {
            let mut cols = Vec::new();
            if self.eat(&Token::RParen) {
                return Ok(cols);
            }
            loop {
                let name = self.parse_ident("column name in ORDER BY")?;
                self.reject_order_by_expression()?;
                cols.push(name);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen, "')' after ORDER BY column list")?;
            Ok(cols)
        } else {
            let name = self.parse_ident("column name in ORDER BY")?;
            if self.peek() == &Token::LParen {
                if name.eq_ignore_ascii_case("tuple") {
                    self.advance(); // consume '('
                    self.expect(&Token::RParen, "')' after tuple(")?;
                    return Ok(Vec::new());
                }
                return Err(DbError::new(
                    "ORDER BY expressions are not supported in MergeTree; use plain column names",
                ));
            }
            self.reject_order_by_expression()?;
            Ok(vec![name])
        }
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        self.expect_kw("DROP")?;
        self.expect_kw("TABLE")?;
        let if_exists = if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.parse_table_name()?;
        Ok(Statement::DropTable { if_exists, name })
    }

    fn parse_show(&mut self) -> Result<Statement> {
        self.expect_kw("SHOW")?;
        self.expect_kw("TABLES")?;
        Ok(Statement::ShowTables)
    }

    fn parse_describe(&mut self) -> Result<Statement> {
        self.advance(); // DESCRIBE / DESC
        self.eat_kw("TABLE");
        let name = self.parse_table_name()?;
        Ok(Statement::DescribeTable { name })
    }

    fn parse_explain(&mut self) -> Result<Statement> {
        self.expect_kw("EXPLAIN")?;
        for word in ["AST", "SYNTAX", "PIPELINE", "ESTIMATE"] {
            if self.is_kw(word) {
                return Err(DbError::new(format!(
                    "EXPLAIN {} is not supported; plain EXPLAIN SELECT is available",
                    word
                )));
            }
        }
        self.eat_kw("PLAN");
        let inner = self.parse_one()?;
        Ok(Statement::Explain(Box::new(inner)))
    }

    fn parse_optimize(&mut self) -> Result<Statement> {
        self.expect_kw("OPTIMIZE")?;
        self.expect_kw("TABLE")?;
        let name = self.parse_table_name()?;
        let final_flag = self.eat_kw("FINAL");
        if !self.at_end() && self.peek() != &Token::Semicolon {
            return Err(DbError::new(format!(
                "Unsupported clause starting at {} in OPTIMIZE TABLE (only OPTIMIZE TABLE t [FINAL] is supported)",
                self.peek().describe()
            )));
        }
        Ok(Statement::Optimize { name, final_flag })
    }

    // ------------------------------------------------------------------
    // Expressions (precedence: OR < AND < NOT < comparison < +- < */% < unary)
    // ------------------------------------------------------------------

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while self.eat_kw("OR") {
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_not()?;
        while self.eat_kw("AND") {
            let right = self.parse_not()?;
            left = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr> {
        if self.eat_kw("NOT") {
            let inner = self.parse_not()?;
            Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(inner),
            })
        } else {
            self.parse_comparison()
        }
    }

    fn parse_comparison(&mut self) -> Result<Expr> {
        let left = self.parse_additive()?;
        let op = if self.eat(&Token::Eq) {
            Some(BinaryOp::Eq)
        } else if self.eat(&Token::Ne) {
            Some(BinaryOp::Ne)
        } else if self.eat(&Token::Lt) {
            Some(BinaryOp::Lt)
        } else if self.eat(&Token::Le) {
            Some(BinaryOp::Le)
        } else if self.eat(&Token::Gt) {
            Some(BinaryOp::Gt)
        } else if self.eat(&Token::Ge) {
            Some(BinaryOp::Ge)
        } else if self.eat_kw("LIKE") {
            Some(BinaryOp::Like)
        } else {
            None
        };
        match op {
            Some(op) => {
                let right = self.parse_additive()?;
                Ok(Expr::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                })
            }
            None => Ok(left),
        }
    }

    fn parse_additive(&mut self) -> Result<Expr> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = if self.eat(&Token::Plus) {
                BinaryOp::Add
            } else if self.eat(&Token::Minus) {
                BinaryOp::Sub
            } else {
                break;
            };
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.eat(&Token::Star) {
                BinaryOp::Mul
            } else if self.eat(&Token::Slash) {
                BinaryOp::Div
            } else if self.eat(&Token::Percent) {
                BinaryOp::Mod
            } else {
                break;
            };
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.eat(&Token::Minus) {
            let inner = self.parse_unary()?;
            Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(inner),
            })
        } else if self.eat(&Token::Plus) {
            self.parse_unary()
        } else {
            self.parse_primary()
        }
    }

    fn parse_call(&mut self, name: String) -> Result<Expr> {
        // current token is '('
        self.advance();
        if name.eq_ignore_ascii_case("cast") {
            let inner = self.parse_expr()?;
            self.expect_kw("AS")?;
            let dtype = self.parse_type_name()?;
            self.expect(&Token::RParen, "')' after CAST")?;
            return Ok(Expr::Cast {
                expr: Box::new(inner),
                dtype,
            });
        }
        let distinct = self.eat_kw("DISTINCT");
        let mut args = Vec::new();
        if !self.eat(&Token::RParen) {
            loop {
                if self.peek() == &Token::Star {
                    self.pos += 1;
                    args.push(Expr::Star { qualifier: None });
                } else {
                    args.push(self.parse_expr()?);
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen, "')' after function arguments")?;
        }
        Ok(Expr::Call {
            name,
            args,
            distinct,
        })
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.peek().clone() {
            Token::Number(raw) => {
                self.pos += 1;
                Ok(Expr::Literal(parse_number_value(&raw)?))
            }
            Token::Str(s) => {
                self.pos += 1;
                Ok(Expr::Literal(Value::Str(s)))
            }
            Token::LParen => {
                self.pos += 1;
                let inner = self.parse_expr()?;
                self.expect(&Token::RParen, "')'")?;
                Ok(inner)
            }
            Token::Ident(word) => {
                self.pos += 1;
                if self.peek() == &Token::LParen {
                    return self.parse_call(word);
                }
                let lower = word.to_ascii_lowercase();
                if lower == "true" {
                    return Ok(Expr::Literal(Value::UInt(1)));
                }
                if lower == "false" {
                    return Ok(Expr::Literal(Value::UInt(0)));
                }
                if lower == "null" {
                    return Err(DbError::new(
                        "NULL literals are not supported (Nullable types are not implemented)",
                    ));
                }
                if is_reserved_keyword(&lower) {
                    return Err(DbError::new(format!(
                        "Expected expression, found keyword '{}'",
                        word.to_ascii_uppercase()
                    )));
                }
                if self.eat(&Token::Dot) {
                    if self.eat(&Token::Star) {
                        return Ok(Expr::Star {
                            qualifier: Some(word),
                        });
                    }
                    let second = self.parse_ident("column name after '.'")?;
                    if self.peek() == &Token::Dot {
                        return Err(DbError::new(
                            "Three-part column references are not supported",
                        ));
                    }
                    return Ok(Expr::Ident {
                        qualifier: Some(word),
                        name: second,
                    });
                }
                Ok(Expr::Ident {
                    qualifier: None,
                    name: word,
                })
            }
            other => Err(DbError::new(format!(
                "Expected expression, found {}",
                other.describe()
            ))),
        }
    }
}
