use std::{error::Error, fmt};

use crate::{sql::{ast::{Assignment, BinaryOp, ColumnDef, CreateTableStmt, DeleteStmt, DropTableStmt, Expr, InsertStmt, JoinClause, JoinType, OrderByItem, SelectItem, SelectStmt, Statement, TableRef, UnaryOp, UpdateStmt}, lexer::{LexError, Lexer, SpannedToken, Token}}, tables::value::{DataType, Value}};

const MAX_DEPTH: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseErrorKind {
  Lex(LexError),
  UnexpectedToken {
    expected: &'static str,
    found: Token,
  },
  UnexpectedEof {
    expected: &'static str,
  },
  InvalidNumber {
    lexeme: String,
    reason: &'static str,
  },
  Unsupported(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
  pub kind: ParseErrorKind,
  pub line: usize,
  pub col: usize,
}

impl ParseError {
  pub fn new(kind: ParseErrorKind, line: usize, col: usize) -> Self {
    Self { kind, line, col }
  }
}

pub type Result<T> = std::result::Result<T, ParseError>;

impl From<LexError> for ParseError {
  fn from(err: LexError) -> Self {
    let line = err.line;
    let col = err.col;
    Self {
      kind: ParseErrorKind::Lex(err),
      line,
      col,
    }
  }
}

impl fmt::Display for ParseError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.kind {
      ParseErrorKind::Lex(e) => write!(f, "{e}"),
      ParseErrorKind::UnexpectedToken { expected, found } => write!(
        f,
        "expected {expected}, found {found:?} at {}:{}",
        self.line, self.col
      ),
      ParseErrorKind::UnexpectedEof { expected } => write!(
        f,
        "unexpected end of input while expecting {expected} at {}:{}",
        self.line, self.col
      ),
      ParseErrorKind::InvalidNumber { lexeme, reason } => write!(
        f,
        "invalid number '{lexeme}' ({reason}) at {}:{}",
        self.line, self.col
      ),
      ParseErrorKind::Unsupported(feature) => write!(
        f,
        "unsupported SQL feature: {feature} at {}:{}",
        self.line, self.col
      ),
    }
  }
}

impl Error for ParseError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match &self.kind {
      ParseErrorKind::Lex(e) => Some(e),
      _ => None,
    }
  }
}

pub struct Parser {
  tokens: Vec<SpannedToken>,
  pos: usize,
  depth: usize,
}

impl Parser {
  pub fn new(tokens: Vec<SpannedToken>) -> Self {
    Self { tokens, pos: 0, depth: 0 }
  }

  pub fn parse_str(input: &str) -> Result<Vec<Statement>> {
    let tokens = Lexer::new(input).tokenize()?;
    Self::new(tokens).parse_script()
  }

  pub fn parse_script(&mut self) -> Result<Vec<Statement>> {
    if self.check(&Token::Eof) {
      return Ok(Vec::new());
    }

    let mut statements = Vec::new();
    statements.push(self.parse_statement()?);

    while self.consume(&Token::Semicolon).is_some() {
      if self.check(&Token::Eof) {
        break;
      }
      statements.push(self.parse_statement()?);
    }

    self.expect_eof("end of script")?;
    Ok(statements)
  }

  pub fn parse_statement(&mut self) -> Result<Statement> {
    let tok = self.peek();
    match &tok.token {
      Token::Create => self.parse_create_table().map(Statement::CreateTable),
      Token::Drop => self.parse_drop_table().map(Statement::DropTable),
      Token::Insert => self.parse_insert().map(Statement::Insert),
      Token::Select => self.parse_select().map(Statement::Select),
      Token::Update => self.parse_update().map(Statement::Update),
      Token::Delete => self.parse_delete().map(Statement::Delete),
      Token::Begin => {
        self.advance();
        Ok(Statement::Begin)
      }
      Token::Commit => {
        self.advance();
        Ok(Statement::Commit)
      }
      Token::Rollback => {
        self.advance();
        Ok(Statement::Rollback)
      }
      Token::Eof => Err(ParseError::new(
        ParseErrorKind::UnexpectedEof {
          expected: "statement",
        },
        tok.line,
        tok.col,
      )),
      _ => Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: "statement",
          found: tok.token.clone(),
        },
        tok.line,
        tok.col,
      )),
    }
  }
  
  fn parse_create_table(&mut self) -> Result<CreateTableStmt> {
    self.expect_token(&Token::Create, "'CREATE'")?;
    self.expect_token(&Token::Table, "'TABLE'")?;

    let if_not_exists = self.consume_if_not_exists()?;

    let table = self.expect_ident("table name")?;
    self.expect_token(&Token::LParen, "'('")?;

    let mut columns = vec![self.parse_column_def()?];
    while self.consume(&Token::Comma).is_some() {
      columns.push(self.parse_column_def()?);
    }

    self.expect_token(&Token::RParen, "')'")?;

    Ok(CreateTableStmt {
      if_not_exists,
      table,
      columns,
    })
  }
  
  fn parse_column_def(&mut self) -> Result<ColumnDef> {
    let name = self.expect_ident("column name")?;
    let data_type = self.parse_data_type()?;
    let primary_key = if self.consume(&Token::Primary).is_some() {
      self.expect_token(&Token::Key, "'KEY'")?;
      true
    } else {
      false
    };
    
    Ok(ColumnDef {
      name,
      data_type,
      primary_key,
    })
  }
  
  fn parse_data_type(&mut self) -> Result<DataType> {
    let tok = self.peek();
    match &tok.token {
      Token::IntType => {
        self.advance();
        Ok(DataType::Int)
      }
      Token::TextType => {
        self.advance();
        Ok(DataType::Text)
      }
      Token::FloatType => {
        self.advance();
        Ok(DataType::Float)
      }
      Token::BoolType => {
        self.advance();
        Ok(DataType::Bool)
      }
      Token::Eof => Err(ParseError::new(
        ParseErrorKind::UnexpectedEof {
          expected: "data type (INT, INTEGER, TEXT, FLOAT, BOOL, BOOLEAN)",
        },
        tok.line,
        tok.col,
      )),
      _ => Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: "data type (INT, INTEGER, TEXT, FLOAT, BOOL, BOOLEAN)",
          found: tok.token.clone(),
        },
        tok.line,
        tok.col,
      )),
    }
  }
  
  fn parse_drop_table(&mut self) -> Result<DropTableStmt> {
    self.expect_token(&Token::Drop, "'DROP'")?;
    self.expect_token(&Token::Table, "'TABLE'")?;

    let if_exists = self.consume_if_exists()?;

    let table = self.expect_ident("table name")?;
    Ok(DropTableStmt { if_exists, table })
  }
  
  fn parse_insert(&mut self) -> Result<InsertStmt> {
    self.expect_token(&Token::Insert, "'INSERT'")?;
    self.expect_token(&Token::Into, "'INTO'")?;
    let table = self.expect_ident("table name")?;

    let columns = if self.consume(&Token::LParen).is_some() {
      let mut cols = vec![self.expect_ident("column name")?];
      while self.consume(&Token::Comma).is_some() {
        cols.push(self.expect_ident("column name")?);
      }
      self.expect_token(&Token::RParen, "')'")?;
      Some(cols)
    } else {
      None
    };

    self.expect_token(&Token::Values, "'VALUES'")?; // moved here

    let mut rows = vec![self.parse_row()?];
    while self.consume(&Token::Comma).is_some() {
      rows.push(self.parse_row()?);
    }

    Ok(InsertStmt { table, columns, rows })
  }
  
  fn parse_row(&mut self) -> Result<Vec<Expr>> {
    self.expect_token(&Token::LParen, "'('")?;let mut exprs = vec![self.parse_expr()?];
    while self.consume(&Token::Comma).is_some() {
      exprs.push(self.parse_expr()?);
    }
    self.expect_token(&Token::RParen, "')'")?;
    
    Ok(exprs)
  }
  
  fn parse_select(&mut self) -> Result<SelectStmt> {
    self.expect_token(&Token::Select, "'SELECT'")?;

    let mut projection = vec![self.parse_select_item()?];
    while self.consume(&Token::Comma).is_some() {
      projection.push(self.parse_select_item()?);
    }

    self.expect_token(&Token::From, "'FROM'")?;
    let from = self.parse_table_ref()?;

    let mut joins = Vec::new();
    while self.is_join_start() {
      joins.push(self.parse_join_clause()?);
    }

    let where_clause = if self.consume(&Token::Where).is_some() {
      Some(self.parse_expr()?)
    } else {
      None
    };

    let order_by = if self.consume(&Token::Order).is_some() {
      self.expect_token(&Token::By, "'BY'")?;
      let mut items = vec![self.parse_order_by_item()?];
      while self.consume(&Token::Comma).is_some() {
        items.push(self.parse_order_by_item()?);
      }
      items
    } else {
      Vec::new()
    };

    let limit = if self.consume(&Token::Limit).is_some() {
      Some(self.parse_u64_limit()?)
    } else {
      None
    };
    
    Ok(SelectStmt {
      projection,
      from,
      joins,
      where_clause,
      order_by,
      limit,
    })
  }
  
  fn parse_select_item(&mut self) -> Result<SelectItem> {
    if self.consume(&Token::Star).is_some() {
      return Ok(SelectItem::Wildcard);
    }

    if let Some(ident) = self.peek_ident()
      && self.peek_nth(1).map(|t| &t.token) == Some(&Token::Dot)
      && self.peek_nth(2).map(|t| &t.token) == Some(&Token::Star) {
        self.advance(); // ident
        self.advance(); // '.'
        self.advance(); // '*'
        return Ok(SelectItem::QualifiedWildcard(ident));
      }
    
    
    let expr = self.parse_expr()?;
    let alias = self.parse_optional_alias()?;
    
    Ok(SelectItem::Expr { expr, alias })
  }
  
  fn parse_table_ref(&mut self) -> Result<TableRef> {
    let name = self.expect_ident("table name")?;
    let alias = self.parse_optional_alias()?;
    
    Ok(TableRef {name, alias })
  }
  
  fn parse_optional_alias(&mut self) -> Result<Option<String>> {
    if self.consume(&Token::As).is_some() || self.is_implicit_alias_start() {
      Ok(Some(self.expect_ident("alias")?))
    } else {
      Ok(None)
    }
  }

  fn is_implicit_alias_start(&self) -> bool {
    matches!(
      self.peek().token,
      Token::Ident(_) | Token::QuotedIdent(_)
    )
  }
  
  fn is_join_start(&self) -> bool {
    matches!(
      self.peek().token,
      Token::Join | Token::Inner | Token::Left | Token::Right | Token::Full | Token::Cross
    )
  }
  
  fn parse_join_clause(&mut self) -> Result<JoinClause> {
    let tok = self.peek();
    let join_type = match &tok.token {
      Token::Inner => {
        self.advance();
        self.expect_token(&Token::Join, "'JOIN'")?;

        JoinType::Inner
      }
      Token::Join => {
        self.advance();
        
        JoinType::Inner
      }
      Token::Left | Token::Right | Token::Full | Token::Cross => {
        return Err(ParseError::new(
          ParseErrorKind::Unsupported("outer/cross JOIN"),
          tok.line,
          tok.col,
        ));
      }
      _ => {
        return Err(ParseError::new(
          ParseErrorKind::UnexpectedToken {
            expected: "JOIN clause",
            found: tok.token.clone(),
          },
          tok.line,
          tok.col,
        ));
      }
    };

    let table = self.parse_table_ref()?;
    self.expect_token(&Token::On, "'ON'")?;
    let on = self.parse_expr()?;

    Ok(JoinClause {
      join_type,
      table,
      on,
    })
  }
  
  fn parse_order_by_item(&mut self) -> Result<OrderByItem> {
    let expr = self.parse_expr()?;
   let descending = self.consume(&Token::Asc).is_none() && self.consume(&Token::Desc).is_some();
    
    Ok(OrderByItem { expr, descending })
  }
  
  fn parse_u64_limit(&mut self) -> Result<u64> {
    let tok = self.peek().clone();
    match &tok.token {
      Token::IntLiteral(lexeme) => {
        self.advance();
        lexeme.parse::<u64>().map_err(|_| {
          ParseError::new(
            ParseErrorKind::InvalidNumber {
              lexeme: lexeme.clone(),
              reason: "integer out of range for u64",
            },
            tok.line,
            tok.col,
          )
        })
      }
      Token::Eof => Err(ParseError::new(
        ParseErrorKind::UnexpectedEof {
          expected: "integer literal for LIMIT",
        },
        tok.line,
        tok.col,
      )),
      _ => Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: "integer literal for LIMIT",
          found: tok.token,
        },
        tok.line,
        tok.col,
      )),
    }
  }
  
  fn parse_update(&mut self) -> Result<UpdateStmt> {
    self.expect_token(&Token::Update, "'UPDATE'")?;
    let table = self.expect_ident("table name")?;
    self.expect_token(&Token::Set, "'SET'")?;

    let mut assignments = vec![self.parse_assignment()?];
    while self.consume(&Token::Comma).is_some() {
      assignments.push(self.parse_assignment()?);
    }

    let where_clause = if self.consume(&Token::Where).is_some() {
      Some(self.parse_expr()?)
    } else {
      None
    };

    Ok(UpdateStmt {
      table,
      assignments,
      where_clause,
    })
  }
  
  fn parse_assignment(&mut self) -> Result<Assignment> {
    let column = self.expect_ident("column name")?;
    self.expect_token(&Token::Eq, "'='")?;
    let value = self.parse_expr()?;
    
    Ok(Assignment { column, value })
  }
  
  fn parse_delete(&mut self) -> Result<DeleteStmt> {
    self.expect_token(&Token::Delete, "'DELETE'")?;
    self.expect_token(&Token::From, "'FROM'")?;
    let table = self.expect_ident("table name")?;

    let where_clause = if self.consume(&Token::Where).is_some() {
      Some(self.parse_expr()?)
    } else {
      None
    };
    
    Ok(DeleteStmt {
      table,
      where_clause,
    })
  }
  
  pub fn parse_expr(&mut self) -> Result<Expr> {
    self.nested(Self::parse_or_expr)
  }
  
  fn parse_or_expr(&mut self) -> Result<Expr> {
    let mut expr = self.parse_and_expr()?;
    while self.consume(&Token::Or).is_some() {
      let right = self.parse_and_expr()?;
      expr = Expr::Binary {
        left: Box::new(expr),
        op: BinaryOp::Or,
        right: Box::new(right),
      };
    }

    Ok(expr)
  }

  fn parse_and_expr(&mut self) -> Result<Expr> {
    let mut expr = self.parse_not_expr()?;
    while self.consume(&Token::And).is_some() {
      let right = self.parse_not_expr()?;
      expr = Expr::Binary {
        left: Box::new(expr),
        op: BinaryOp::And,
        right: Box::new(right),
      };
    }

    Ok(expr)
  }
  
  fn parse_not_expr(&mut self) -> Result<Expr> {
    if self.consume(&Token::Not).is_some() {
      let inner = self.nested(Self::parse_not_expr)?;
      Ok(Expr::Unary {
        op: UnaryOp::Not,
        expr: Box::new(inner),
      })
    } else {
      self.parse_comparison()
    }
  }
  
  fn parse_comparison(&mut self) -> Result<Expr> {
    let expr = self.parse_arith_expr()?;

    if self.consume(&Token::Is).is_some() {
      let negated = self.consume(&Token::Not).is_some();
      self.expect_token(&Token::Null, "'NULL'")?;
      return Ok(Expr::IsNull {
        expr: Box::new(expr),
        negated,
      });
    }

    if let Some(op) = self.consume_comp_op() {
      let right = self.parse_arith_expr()?;
      return Ok(Expr::Binary {
        left: Box::new(expr),
        op,
        right: Box::new(right),
      });
    }

    Ok(expr)
  }
  
  fn consume_comp_op(&mut self) -> Option<BinaryOp> {
    let op = match self.peek().token {
      Token::Eq => BinaryOp::Eq,
      Token::NotEq => BinaryOp::NotEq,
      Token::Lt => BinaryOp::Lt,
      Token::LtEq => BinaryOp::LtEq,
      Token::Gt => BinaryOp::Gt,
      Token::GtEq => BinaryOp::GtEq,
      _ => return None,
    };
    self.advance();

    Some(op)
  }
  
  fn parse_arith_expr(&mut self) -> Result<Expr> {
    let mut expr = self.parse_term()?;
    loop {
      let op = match self.peek().token {
        Token::Plus => BinaryOp::Add,
        Token::Minus => BinaryOp::Sub,
        _ => break,
      };

      self.advance();
      let right = self.parse_term()?;
      expr = Expr::Binary {
        left: Box::new(expr),
        op,
        right: Box::new(right),
      };
    }

    Ok(expr)
  }
  
  fn parse_term(&mut self) -> Result<Expr> {
    let mut expr = self.parse_unary()?;
    loop {
      let op = match self.peek().token {
        Token::Star => BinaryOp::Mul,
        Token::Slash => BinaryOp::Div,
        Token::Percent => BinaryOp::Mod,
        _ => break,
      };

      self.advance();
      let right = self.parse_unary()?;
      expr = Expr::Binary {
        left: Box::new(expr),
        op,
        right: Box::new(right),
      };
    }

    Ok(expr)
  }
  
  fn parse_unary(&mut self) -> Result<Expr> {
    if self.consume(&Token::Minus).is_none() {
      return self.parse_primary();
    }

    let tok = self.peek().clone();
    if let Token::IntLiteral(lexeme) = &tok.token {
      self.advance();
      let val = format!("-{lexeme}").parse::<i64>().map_err(|_| {
        ParseError::new(
          ParseErrorKind::InvalidNumber {
            lexeme: format!("-{lexeme}"),
            reason: "integer out of range for i64",
          },
          tok.line,
          tok.col,
        )
      })?;
      return Ok(Expr::Literal(Value::Int(val)));
    }

    let inner = self.nested(Self::parse_unary)?;
    
    Ok(Expr::Unary { op: UnaryOp::Neg, expr: Box::new(inner) })
  }
  
  fn parse_primary(&mut self) -> Result<Expr> {
    let tok = self.peek().clone();
    match &tok.token {
      Token::IntLiteral(lexeme) => {
        self.advance();
        let val = lexeme.parse::<i64>().map_err(|_| {
          ParseError::new(
            ParseErrorKind::InvalidNumber {
              lexeme: lexeme.clone(),
              reason: "integer out of range for i64",
            },
            tok.line,
            tok.col,
          )
        })?;
        
        Ok(Expr::Literal(Value::Int(val)))
      }      
      Token::FloatLiteral(lexeme) => {
        self.advance();
        let val = lexeme.parse::<f64>().map_err(|_| {
          ParseError::new(
            ParseErrorKind::InvalidNumber {
              lexeme: lexeme.clone(),
              reason: "invalid f64 literal",
            },
            tok.line,
            tok.col,
          )
        })?;
        
        Ok(Expr::Literal(Value::Float(val)))
      }
      Token::StringLiteral(s) => {
        self.advance();
        
        Ok(Expr::Literal(Value::Text(s.to_string())))
      }
      Token::BoolLiteral(b) => {
        self.advance();
        
        Ok(Expr::Literal(Value::Bool(*b)))
      }
      Token::Null => {
        self.advance();
        Ok(Expr::Literal(Value::Null))
      }
      Token::Ident(_) | Token::QuotedIdent(_) => {
        let first = self.expect_ident("identifier")?;

        if self.consume(&Token::Dot).is_some() {
          let second = self.expect_ident("column name")?;
          Ok(Expr::ColumnRef {
            table: Some(first),
            column: second,
          })
        } else {
          Ok(Expr::ColumnRef {
            table: None,
            column: first,
          })
        }
      }
      Token::LParen => {
        self.advance();
        let expr = self.parse_expr()?;
        self.expect_token(&Token::RParen, "')'")?;

        Ok(expr)
      }
      Token::Eof => Err(ParseError::new(
        ParseErrorKind::UnexpectedEof {
          expected: "expression",
        },
        tok.line,
        tok.col,
      )),
      _ => Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: "expression",
          found: tok.token,
        },
        tok.line,
        tok.col,
      )),
    }
  }
  
  fn peek(&self) -> &SpannedToken {
    self
      .tokens
      .get(self.pos)
      .unwrap_or_else(|| self.tokens.last().expect("tokens should contain Eof"))
  }

  fn peek_nth(&self, offset: usize) -> Option<&SpannedToken> {
    self.tokens.get(self.pos + offset)
  }

  fn peek_ident(&self) -> Option<String> {
    match &self.peek().token {
      Token::Ident(name) | Token::QuotedIdent(name) => Some(name.clone()),
      _ => None,
    }
  }

  fn check(&self, expected: &Token) -> bool {
    &self.peek().token == expected
  }

  fn advance(&mut self) {
    if self.pos + 1 < self.tokens.len() {
      self.pos += 1;
    }
  }

  fn consume(&mut self, expected: &Token) -> Option<SpannedToken> {
    if self.check(expected) {
      let tok = self.peek().clone();
      self.advance();
      Some(tok)
    } else {
      None
    }
  }

  fn expect_token(&mut self, expected_tok: &Token, expected_desc: &'static str) -> Result<SpannedToken> {
    let tok = self.peek().clone();
    if &tok.token == expected_tok {
      self.advance();
      Ok(tok)
    } else if tok.token == Token::Eof {
      Err(ParseError::new(
        ParseErrorKind::UnexpectedEof {
          expected: expected_desc,
        },
        tok.line,
        tok.col,
      ))
    } else {
      Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: expected_desc,
          found: tok.token,
        },
        tok.line,
        tok.col,
      ))
    }
  }

  fn expect_ident(&mut self, expected_desc: &'static str) -> Result<String> {
    let tok = self.peek().clone();
    match &tok.token {
      Token::Ident(name) | Token::QuotedIdent(name) => {
        let name = name.clone();
        self.advance();
        Ok(name)
      }
      Token::Eof => Err(ParseError::new(
        ParseErrorKind::UnexpectedEof {
          expected: expected_desc,
        },
        tok.line,
        tok.col,
      )),
      _ => Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: expected_desc,
          found: tok.token,
        },
        tok.line,
        tok.col,
      )),
    }
  }

  fn expect_eof(&mut self, expected_desc: &'static str) -> Result<()> {
    let tok = self.peek();
    if tok.token == Token::Eof {
      Ok(())
    } else {
      Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: expected_desc,
          found: tok.token.clone(),
        },
        tok.line,
        tok.col,
      ))
    }
  }

  fn consume_if_not_exists(&mut self) -> Result<bool> {
    if !self.consume_keyword_ident("IF") {
      return Ok(false);
    }
    self.expect_token(&Token::Not, "'NOT'")?;
    self.expect_keyword_ident("EXISTS")?;
    Ok(true)
  }

  fn consume_if_exists(&mut self) -> Result<bool> {
    if !self.consume_keyword_ident("IF") {
      return Ok(false);
    }
    self.expect_keyword_ident("EXISTS")?;
    Ok(true)
  }

  fn consume_keyword_ident(&mut self, kw: &str) -> bool {
    if matches!(&self.peek().token, Token::Ident(name) if name.eq_ignore_ascii_case(kw)) {
      self.advance();
      true
    } else {
      false
    }
  }

  fn expect_keyword_ident(&mut self, kw: &'static str) -> Result<()> {
    let tok = self.peek().clone();
    match &tok.token {
      Token::Ident(name) if name.eq_ignore_ascii_case(kw) => {
        self.advance();
        Ok(())
      }
      Token::Eof => Err(ParseError::new(
        ParseErrorKind::UnexpectedEof { expected: kw },
        tok.line,
        tok.col,
      )),
      _ => Err(ParseError::new(
        ParseErrorKind::UnexpectedToken {
          expected: kw,
          found: tok.token,
        },
        tok.line,
        tok.col,
      )),
    }
  }

  fn nested<T>(&mut self, f: fn(&mut Self) -> Result<T>) -> Result<T> {
    if self.depth >= MAX_DEPTH {
      let tok = self.peek();
      return Err(ParseError::new(
        ParseErrorKind::Unsupported("expression nested too deeply"),
        tok.line,
        tok.col,
      ));
    }
    self.depth += 1;
    let result = f(self);
    self.depth -= 1;
    result
  }
}

#[cfg(test)]
mod tests {
  use super::*;
 
  fn parse(sql: &str) -> Vec<Statement> {
    Parser::parse_str(sql).unwrap_or_else(|e| panic!("failed to parse {sql:?}: {e}"))
  }
 
  fn parse_one(sql: &str) -> Statement {
    let mut stmts = parse(sql);
    assert_eq!(stmts.len(), 1, "expected exactly one statement for {sql:?}");
    stmts.remove(0)
  }
 
  fn parse_err(sql: &str) -> ParseError {
    match Parser::parse_str(sql) {
      Ok(s) => panic!("expected error for {sql:?}, got {s:?}"),
      Err(e) => e,
    }
  }
 
  fn select(sql: &str) -> SelectStmt {
    match parse_one(sql) {
      Statement::Select(s) => s,
      other => panic!("expected SELECT, got {other:?}"),
    }
  }
 
  fn expr(sql: &str) -> Expr {
    let tokens = Lexer::new(sql).tokenize().unwrap();
    Parser::new(tokens).parse_expr().unwrap()
  }
 
  fn int(n: i64) -> Expr {
    Expr::Literal(Value::Int(n))
  }
 
  fn col(name: &str) -> Expr {
    Expr::ColumnRef { table: None, column: name.to_string() }
  }
 
  fn qcol(table: &str, name: &str) -> Expr {
    Expr::ColumnRef { table: Some(table.to_string()), column: name.to_string() }
  }
 
  fn bin(l: Expr, op: BinaryOp, r: Expr) -> Expr {
    Expr::Binary { left: Box::new(l), op, right: Box::new(r) }
  }
 
  fn unary(op: UnaryOp, e: Expr) -> Expr {
    Expr::Unary { op, expr: Box::new(e) }
  }
 
  fn assert_eof_expecting(e: &ParseError, what: &str) {
    match &e.kind {
      ParseErrorKind::UnexpectedEof { expected } => assert_eq!(*expected, what),
      other => panic!("expected UnexpectedEof({what:?}), got {other:?}"),
    }
  }
 
  fn assert_unexpected_expecting(e: &ParseError, what: &str) {
    match &e.kind {
      ParseErrorKind::UnexpectedToken { expected, .. } => assert_eq!(*expected, what),
      other => panic!("expected UnexpectedToken({what:?}), got {other:?}"),
    }
  }
 
  #[test]
  fn empty_input_yields_no_statements() {
    assert_eq!(parse(""), vec![]);
    assert_eq!(parse("   \n\t "), vec![]);
  }
 
  #[test]
  fn transaction_control_statements() {
    assert_eq!(parse_one("BEGIN"), Statement::Begin);
    assert_eq!(parse_one("COMMIT"), Statement::Commit);
    assert_eq!(parse_one("ROLLBACK"), Statement::Rollback);
    assert_eq!(parse_one("begin;"), Statement::Begin);
  }
 
  #[test]
  fn multiple_statements_with_and_without_trailing_semicolon() {
    assert_eq!(
      parse("BEGIN; COMMIT"),
      vec![Statement::Begin, Statement::Commit]
    );
    assert_eq!(
      parse("BEGIN; COMMIT;"),
      vec![Statement::Begin, Statement::Commit]
    );
    assert_eq!(parse("BEGIN;").len(), 1);
  }
 
  #[test]
  fn missing_semicolon_between_statements_is_an_error() {
    let e = parse_err("BEGIN COMMIT");
    assert_unexpected_expecting(&e, "end of script");
  }
 
  #[test]
  fn lone_semicolon_and_double_semicolon_are_errors() {
    assert_unexpected_expecting(&parse_err(";"), "statement");
    assert_unexpected_expecting(&parse_err("BEGIN;;"), "statement");
  }
 
  #[test]
  fn non_statement_token_is_rejected() {
    assert_unexpected_expecting(&parse_err("42"), "statement");
    assert_unexpected_expecting(&parse_err("FROM"), "statement");
  }
 
  #[test]
  fn parse_statement_on_eof_reports_unexpected_eof() {
    let tokens = Lexer::new("").tokenize().unwrap();
    let e = Parser::new(tokens).parse_statement().unwrap_err();
    assert_eof_expecting(&e, "statement");
  }
 
  #[test]
  fn create_table_basic() {
    let stmt = parse_one("CREATE TABLE users (id INT PRIMARY KEY, name TEXT, score FLOAT, ok BOOL)");
    assert_eq!(
      stmt,
      Statement::CreateTable(CreateTableStmt {
        if_not_exists: false,
        table: "users".into(),
        columns: vec![
          ColumnDef { name: "id".into(), data_type: DataType::Int, primary_key: true },
          ColumnDef { name: "name".into(), data_type: DataType::Text, primary_key: false },
          ColumnDef { name: "score".into(), data_type: DataType::Float, primary_key: false },
          ColumnDef { name: "ok".into(), data_type: DataType::Bool, primary_key: false },
        ],
      })
    );
  }
 
  #[test]
  fn create_table_type_aliases() {
    let Statement::CreateTable(c) = parse_one("CREATE TABLE t (a INTEGER, b BOOLEAN)") else {
      panic!("expected CREATE TABLE");
    };
    assert_eq!(c.columns[0].data_type, DataType::Int);
    assert_eq!(c.columns[1].data_type, DataType::Bool);
  }
 
  #[test]
  fn create_table_if_not_exists() {
    let Statement::CreateTable(c) = parse_one("CREATE TABLE IF NOT EXISTS t (a INT)") else {
      panic!("expected CREATE TABLE");
    };
    assert!(c.if_not_exists);
    assert_eq!(c.table, "t");
 
    let Statement::CreateTable(c) = parse_one("create table if not exists t (a int)") else {
      panic!("expected CREATE TABLE");
    };
    assert!(c.if_not_exists);
  }
 
  #[test]
  fn create_table_quoted_identifiers() {
    let Statement::CreateTable(c) = parse_one(r#"CREATE TABLE "my table" ("my col" INT)"#) else {
      panic!("expected CREATE TABLE");
    };
    assert_eq!(c.table, "my table");
    assert_eq!(c.columns[0].name, "my col");
  }
 
  #[test]
  fn create_table_errors() {
    assert_unexpected_expecting(&parse_err("CREATE INDEX x"), "'TABLE'");
    assert_eof_expecting(&parse_err("CREATE TABLE"), "table name");
    assert_eof_expecting(&parse_err("CREATE TABLE t"), "'('");
    assert_unexpected_expecting(&parse_err("CREATE TABLE t ()"), "column name");
    assert_unexpected_expecting(&parse_err("CREATE TABLE t (a VARCHAR)"), "data type (INT, INTEGER, TEXT, FLOAT, BOOL, BOOLEAN)");
    assert_eof_expecting(&parse_err("CREATE TABLE t (a"), "data type (INT, INTEGER, TEXT, FLOAT, BOOL, BOOLEAN)");
    assert_eof_expecting(&parse_err("CREATE TABLE t (a INT"), "')'");
    assert_eof_expecting(&parse_err("CREATE TABLE t (a INT PRIMARY"), "'KEY'");
    assert_unexpected_expecting(&parse_err("CREATE TABLE t (a INT,)"), "column name");
  }
 
  #[test]
  fn create_table_if_not_exists_errors() {
    assert_eof_expecting(&parse_err("CREATE TABLE IF"), "'NOT'");
    assert_unexpected_expecting(&parse_err("CREATE TABLE IF EXISTS t (a INT)"), "'NOT'");
    assert_eof_expecting(&parse_err("CREATE TABLE IF NOT"), "EXISTS");
    assert_unexpected_expecting(&parse_err("CREATE TABLE IF NOT t (a INT)"), "EXISTS");
  }
 
  #[test]
  fn drop_table_variants() {
    assert_eq!(
      parse_one("DROP TABLE t"),
      Statement::DropTable(DropTableStmt { if_exists: false, table: "t".into() })
    );
    assert_eq!(
      parse_one("DROP TABLE IF EXISTS t"),
      Statement::DropTable(DropTableStmt { if_exists: true, table: "t".into() })
    );
  }
 
  #[test]
  fn drop_table_errors() {
    assert_unexpected_expecting(&parse_err("DROP t"), "'TABLE'");
    assert_eof_expecting(&parse_err("DROP TABLE"), "table name");
    assert_eof_expecting(&parse_err("DROP TABLE IF"), "EXISTS");
    assert_eof_expecting(&parse_err("DROP TABLE IF EXISTS"), "table name");
  }
 
  #[test]
  fn insert_without_column_list() {
    assert_eq!(
      parse_one("INSERT INTO t VALUES (1, 'a')"),
      Statement::Insert(InsertStmt {
        table: "t".into(),
        columns: None,
        rows: vec![vec![int(1), Expr::Literal(Value::Text("a".into()))]],
      })
    );
  }
 
  #[test]
  fn insert_with_columns_and_multiple_rows() {
    assert_eq!(
      parse_one("INSERT INTO t (a, b) VALUES (1, 2), (3, 4)"),
      Statement::Insert(InsertStmt {
        table: "t".into(),
        columns: Some(vec!["a".into(), "b".into()]),
        rows: vec![vec![int(1), int(2)], vec![int(3), int(4)]],
      })
    );
  }
 
  #[test]
  fn insert_all_literal_kinds() {
    let Statement::Insert(i) = parse_one("INSERT INTO t VALUES (1, 'x', 2.5, TRUE, FALSE, NULL)") else {
      panic!("expected INSERT");
    };
    assert_eq!(
      i.rows[0],
      vec![
        int(1),
        Expr::Literal(Value::Text("x".into())),
        Expr::Literal(Value::Float(2.5)),
        Expr::Literal(Value::Bool(true)),
        Expr::Literal(Value::Bool(false)),
        Expr::Literal(Value::Null),
      ]
    );
  }
 
  #[test]
  fn insert_accepts_expressions_in_values() {
    let Statement::Insert(i) = parse_one("INSERT INTO t VALUES (1 + 2, -3)") else {
      panic!("expected INSERT");
    };
    assert_eq!(i.rows[0][0], bin(int(1), BinaryOp::Add, int(2)));
    assert_eq!(i.rows[0][1], int(-3));
  }
 
  #[test]
  fn insert_errors() {
    assert_unexpected_expecting(&parse_err("INSERT t VALUES (1)"), "'INTO'");
    assert_eof_expecting(&parse_err("INSERT INTO"), "table name");
    assert_eof_expecting(&parse_err("INSERT INTO t"), "'VALUES'");
    assert_eof_expecting(&parse_err("INSERT INTO t (a)"), "'VALUES'");
    assert_unexpected_expecting(&parse_err("INSERT INTO t (a,) VALUES (1)"), "column name");
    assert_eof_expecting(&parse_err("INSERT INTO t VALUES"), "'('");
    assert_eof_expecting(&parse_err("INSERT INTO t VALUES (1"), "')'");
    assert_unexpected_expecting(&parse_err("INSERT INTO t VALUES ()"), "expression");
    assert_unexpected_expecting(&parse_err("INSERT INTO t VALUES (1,)"), "expression");
    assert_eof_expecting(&parse_err("INSERT INTO t VALUES (1),"), "'('");
  }
 
  #[test]
  fn select_wildcard() {
    let s = select("SELECT * FROM t");
    assert_eq!(s.projection, vec![SelectItem::Wildcard]);
    assert_eq!(s.from, TableRef { name: "t".into(), alias: None });
    assert!(s.joins.is_empty());
    assert_eq!(s.where_clause, None);
    assert!(s.order_by.is_empty());
    assert_eq!(s.limit, None);
  }
 
  #[test]
  fn select_qualified_wildcard() {
    let s = select("SELECT t.*, u.a FROM t JOIN u ON t.id = u.id");
    assert_eq!(s.projection[0], SelectItem::QualifiedWildcard("t".into()));
    assert_eq!(
      s.projection[1],
      SelectItem::Expr { expr: qcol("u", "a"), alias: None }
    );
  }
 
  #[test]
  fn select_expression_aliases() {
    let s = select("SELECT a AS x, b y, c FROM t");
    assert_eq!(s.projection[0], SelectItem::Expr { expr: col("a"), alias: Some("x".into()) });
    assert_eq!(s.projection[1], SelectItem::Expr { expr: col("b"), alias: Some("y".into()) });
    assert_eq!(s.projection[2], SelectItem::Expr { expr: col("c"), alias: None });
  }
 
  #[test]
  fn select_alias_can_be_quoted() {
    let s = select(r#"SELECT a AS "my alias" FROM t"#);
    assert_eq!(
      s.projection[0],
      SelectItem::Expr { expr: col("a"), alias: Some("my alias".into()) }
    );
  }
 
  #[test]
  fn select_computed_expression_projection() {
    let s = select("SELECT a + 1 AS next FROM t");
    assert_eq!(
      s.projection[0],
      SelectItem::Expr {
        expr: bin(col("a"), BinaryOp::Add, int(1)),
        alias: Some("next".into()),
      }
    );
  }
 
  #[test]
  fn select_table_alias_with_and_without_as() {
    assert_eq!(
      select("SELECT * FROM users AS u").from,
      TableRef { name: "users".into(), alias: Some("u".into()) }
    );
    assert_eq!(
      select("SELECT * FROM users u").from,
      TableRef { name: "users".into(), alias: Some("u".into()) }
    );
  }
 
  #[test]
  fn select_join_and_inner_join_are_equivalent() {
    let a = select("SELECT * FROM a JOIN b ON a.id = b.id");
    let b = select("SELECT * FROM a INNER JOIN b ON a.id = b.id");
    assert_eq!(a, b);
    assert_eq!(a.joins.len(), 1);
    assert_eq!(a.joins[0].join_type, JoinType::Inner);
    assert_eq!(a.joins[0].table, TableRef { name: "b".into(), alias: None });
    assert_eq!(a.joins[0].on, bin(qcol("a", "id"), BinaryOp::Eq, qcol("b", "id")));
  }
 
  #[test]
  fn select_multiple_joins_with_aliases() {
    let s = select("SELECT * FROM a x JOIN b y ON x.i = y.i JOIN c z ON y.j = z.j WHERE x.k = 1");
    assert_eq!(s.joins.len(), 2);
    assert_eq!(s.joins[1].table.alias.as_deref(), Some("z"));
    assert!(s.where_clause.is_some());
  }
 
  #[test]
  fn unsupported_joins_are_reported() {
    for kw in ["LEFT", "RIGHT", "FULL", "CROSS"] {
      let e = parse_err(&format!("SELECT * FROM a {kw} JOIN b ON a.i = b.i"));
      assert_eq!(e.kind, ParseErrorKind::Unsupported("outer/cross JOIN"), "for {kw}");
    }
  }
 
  #[test]
  fn join_errors() {
    assert_unexpected_expecting(&parse_err("SELECT * FROM a INNER b ON a.i = b.i"), "'JOIN'");
    assert_eof_expecting(&parse_err("SELECT * FROM a JOIN b"), "'ON'");
    assert_eof_expecting(&parse_err("SELECT * FROM a JOIN"), "table name");
    assert_eof_expecting(&parse_err("SELECT * FROM a JOIN b ON"), "expression");
  }
 
  #[test]
  fn select_where_order_limit() {
    let s = select("SELECT * FROM t WHERE a > 1 ORDER BY a DESC, b ASC, c LIMIT 10");
    assert_eq!(s.where_clause, Some(bin(col("a"), BinaryOp::Gt, int(1))));
    assert_eq!(
      s.order_by,
      vec![
        OrderByItem { expr: col("a"), descending: true },
        OrderByItem { expr: col("b"), descending: false },
        OrderByItem { expr: col("c"), descending: false },
      ]
    );
    assert_eq!(s.limit, Some(10));
  }
 
  #[test]
  fn limit_bounds() {
    assert_eq!(select("SELECT * FROM t LIMIT 0").limit, Some(0));
    assert_eq!(
      select("SELECT * FROM t LIMIT 18446744073709551615").limit,
      Some(u64::MAX)
    );
    let e = parse_err("SELECT * FROM t LIMIT 18446744073709551616");
    assert!(matches!(
      e.kind,
      ParseErrorKind::InvalidNumber { reason: "integer out of range for u64", .. }
    ));
  }
 
  #[test]
  fn limit_errors() {
    assert_eof_expecting(&parse_err("SELECT * FROM t LIMIT"), "integer literal for LIMIT");
    assert_unexpected_expecting(&parse_err("SELECT * FROM t LIMIT -1"), "integer literal for LIMIT");
    assert_unexpected_expecting(&parse_err("SELECT * FROM t LIMIT 1.5"), "integer literal for LIMIT");
    assert_unexpected_expecting(&parse_err("SELECT * FROM t LIMIT 'x'"), "integer literal for LIMIT");
  }
 
  #[test]
  fn select_clause_order_is_enforced() {
    assert_unexpected_expecting(&parse_err("SELECT * FROM t LIMIT 1 WHERE a = 1"), "end of script");
    assert_unexpected_expecting(&parse_err("SELECT * FROM t ORDER a"), "'BY'");
    assert_eof_expecting(&parse_err("SELECT * FROM t ORDER BY"), "expression");
    assert_eof_expecting(&parse_err("SELECT * FROM t WHERE"), "expression");
  }
 
  #[test]
  fn select_errors() {
    assert_eof_expecting(&parse_err("SELECT"), "expression");
    assert_eof_expecting(&parse_err("SELECT 1"), "'FROM'");
    assert_eof_expecting(&parse_err("SELECT * FROM"), "table name");
    assert_unexpected_expecting(&parse_err("SELECT a, FROM t"), "expression");
    assert_unexpected_expecting(&parse_err("SELECT * FROM t extra stuff"), "end of script");
  }
 
  #[test]
  fn update_with_and_without_where() {
    assert_eq!(
      parse_one("UPDATE t SET a = 1, b = b + 1 WHERE id = 5"),
      Statement::Update(UpdateStmt {
        table: "t".into(),
        assignments: vec![
          Assignment { column: "a".into(), value: int(1) },
          Assignment { column: "b".into(), value: bin(col("b"), BinaryOp::Add, int(1)) },
        ],
        where_clause: Some(bin(col("id"), BinaryOp::Eq, int(5))),
      })
    );
 
    let Statement::Update(u) = parse_one("UPDATE t SET a = NULL") else {
      panic!("expected UPDATE");
    };
    assert_eq!(u.where_clause, None);
    assert_eq!(u.assignments[0].value, Expr::Literal(Value::Null));
  }
 
  #[test]
  fn update_errors() {
    assert_eof_expecting(&parse_err("UPDATE"), "table name");
    assert_eof_expecting(&parse_err("UPDATE t"), "'SET'");
    assert_eof_expecting(&parse_err("UPDATE t SET"), "column name");
    assert_eof_expecting(&parse_err("UPDATE t SET a"), "'='");
    assert_unexpected_expecting(&parse_err("UPDATE t SET a 1"), "'='");
    assert_eof_expecting(&parse_err("UPDATE t SET a ="), "expression");
    assert_eof_expecting(&parse_err("UPDATE t SET a = 1,"), "column name");
  }
 
  #[test]
  fn delete_with_and_without_where() {
    assert_eq!(
      parse_one("DELETE FROM t"),
      Statement::Delete(DeleteStmt { table: "t".into(), where_clause: None })
    );
    assert_eq!(
      parse_one("DELETE FROM t WHERE a = 1"),
      Statement::Delete(DeleteStmt {
        table: "t".into(),
        where_clause: Some(bin(col("a"), BinaryOp::Eq, int(1))),
      })
    );
  }
 
  #[test]
  fn delete_errors() {
    assert_unexpected_expecting(&parse_err("DELETE t"), "'FROM'");
    assert_eof_expecting(&parse_err("DELETE FROM"), "table name");
    assert_eof_expecting(&parse_err("DELETE FROM t WHERE"), "expression");
  }
 
  #[test]
  fn mul_binds_tighter_than_add() {
    assert_eq!(
      expr("1 + 2 * 3"),
      bin(int(1), BinaryOp::Add, bin(int(2), BinaryOp::Mul, int(3)))
    );
    assert_eq!(
      expr("1 * 2 + 3"),
      bin(bin(int(1), BinaryOp::Mul, int(2)), BinaryOp::Add, int(3))
    );
  }
 
  #[test]
  fn parentheses_override_precedence() {
    assert_eq!(
      expr("(1 + 2) * 3"),
      bin(bin(int(1), BinaryOp::Add, int(2)), BinaryOp::Mul, int(3))
    );
  }
 
  #[test]
  fn arithmetic_is_left_associative() {
    assert_eq!(
      expr("1 - 2 - 3"),
      bin(bin(int(1), BinaryOp::Sub, int(2)), BinaryOp::Sub, int(3))
    );
    assert_eq!(
      expr("8 / 4 / 2"),
      bin(bin(int(8), BinaryOp::Div, int(4)), BinaryOp::Div, int(2))
    );
    assert_eq!(
      expr("7 % 4 * 2"),
      bin(bin(int(7), BinaryOp::Mod, int(4)), BinaryOp::Mul, int(2))
    );
  }
 
  #[test]
  fn and_binds_tighter_than_or() {
    assert_eq!(
      expr("a OR b AND c"),
      bin(col("a"), BinaryOp::Or, bin(col("b"), BinaryOp::And, col("c")))
    );
    assert_eq!(
      expr("a AND b OR c"),
      bin(bin(col("a"), BinaryOp::And, col("b")), BinaryOp::Or, col("c"))
    );
  }
 
  #[test]
  fn not_binds_looser_than_comparison_but_tighter_than_and() {
    assert_eq!(
      expr("NOT a = b"),
      unary(UnaryOp::Not, bin(col("a"), BinaryOp::Eq, col("b")))
    );
    assert_eq!(
      expr("NOT a AND b"),
      bin(unary(UnaryOp::Not, col("a")), BinaryOp::And, col("b"))
    );
    assert_eq!(
      expr("NOT NOT a"),
      unary(UnaryOp::Not, unary(UnaryOp::Not, col("a")))
    );
  }
 
  #[test]
  fn comparison_binds_looser_than_arithmetic() {
    assert_eq!(
      expr("a + 1 < b * 2"),
      bin(
        bin(col("a"), BinaryOp::Add, int(1)),
        BinaryOp::Lt,
        bin(col("b"), BinaryOp::Mul, int(2)),
      )
    );
  }
 
  #[test]
  fn all_comparison_operators() {
    assert_eq!(expr("a = 1"), bin(col("a"), BinaryOp::Eq, int(1)));
    assert_eq!(expr("a < 1"), bin(col("a"), BinaryOp::Lt, int(1)));
    assert_eq!(expr("a <= 1"), bin(col("a"), BinaryOp::LtEq, int(1)));
    assert_eq!(expr("a > 1"), bin(col("a"), BinaryOp::Gt, int(1)));
    assert_eq!(expr("a >= 1"), bin(col("a"), BinaryOp::GtEq, int(1)));
  }
 
  #[test]
  fn not_equal_operator_spellings() {
    assert_eq!(expr("a != 1"), bin(col("a"), BinaryOp::NotEq, int(1)));
  }
 
  #[test]
  fn not_equal_operator_angle_bracket_spelling() {
    assert_eq!(expr("a <> 1"), bin(col("a"), BinaryOp::NotEq, int(1)));
  }
 
  #[test]
  fn comparisons_do_not_chain() {
    assert_unexpected_expecting(&parse_err("SELECT * FROM t WHERE 1 < 2 < 3"), "end of script");
  }
 
  #[test]
  fn is_null_and_is_not_null() {
    assert_eq!(
      expr("a IS NULL"),
      Expr::IsNull { expr: Box::new(col("a")), negated: false }
    );
    assert_eq!(
      expr("a IS NOT NULL"),
      Expr::IsNull { expr: Box::new(col("a")), negated: true }
    );
    assert_eq!(
      expr("a + 1 IS NULL"),
      Expr::IsNull {
        expr: Box::new(bin(col("a"), BinaryOp::Add, int(1))),
        negated: false,
      }
    );
  }
 
  #[test]
  fn is_null_errors() {
    assert_eof_expecting(&parse_err("SELECT * FROM t WHERE a IS"), "'NULL'");
    assert_unexpected_expecting(&parse_err("SELECT * FROM t WHERE a IS 5"), "'NULL'");
    assert_eof_expecting(&parse_err("SELECT * FROM t WHERE a IS NOT"), "'NULL'");
  }
 
  #[test]
  fn literal_kinds() {
    assert_eq!(expr("42"), int(42));
    assert_eq!(expr("2.5"), Expr::Literal(Value::Float(2.5)));
    assert_eq!(expr("'hi'"), Expr::Literal(Value::Text("hi".into())));
    assert_eq!(expr("TRUE"), Expr::Literal(Value::Bool(true)));
    assert_eq!(expr("false"), Expr::Literal(Value::Bool(false)));
    assert_eq!(expr("NULL"), Expr::Literal(Value::Null));
  }
 
  #[test]
  fn negative_integer_literals_are_folded() {
    assert_eq!(expr("-5"), int(-5));
    assert_eq!(expr("-9223372036854775808"), int(i64::MIN));
    assert_eq!(expr("9223372036854775807"), int(i64::MAX));
  }
 
  #[test]
  fn negative_non_integer_operands_use_unary_neg() {
    assert_eq!(expr("-a"), unary(UnaryOp::Neg, col("a")));
    assert_eq!(expr("-2.5"), unary(UnaryOp::Neg, Expr::Literal(Value::Float(2.5))));
    assert_eq!(expr("-(1)"), unary(UnaryOp::Neg, int(1)));
    assert_eq!(expr("- -5"), unary(UnaryOp::Neg, int(-5)));
  }
 
  #[test]
  fn unary_minus_binds_tighter_than_mul_and_binary_minus() {
    assert_eq!(expr("-2 * 3"), bin(int(-2), BinaryOp::Mul, int(3)));
    assert_eq!(expr("2 - -3"), bin(int(2), BinaryOp::Sub, int(-3)));
    assert_eq!(expr("2 - 3"), bin(int(2), BinaryOp::Sub, int(3)));
  }
 
  #[test]
  fn integer_overflow_is_reported() {
    let e = parse_err("SELECT 9223372036854775808 FROM t");
    match e.kind {
      ParseErrorKind::InvalidNumber { lexeme, reason } => {
        assert_eq!(lexeme, "9223372036854775808");
        assert_eq!(reason, "integer out of range for i64");
      }
      other => panic!("unexpected {other:?}"),
    }
 
    let e = parse_err("SELECT -9223372036854775809 FROM t");
    match e.kind {
      ParseErrorKind::InvalidNumber { lexeme, .. } => assert_eq!(lexeme, "-9223372036854775809"),
      other => panic!("unexpected {other:?}"),
    }
  }
 
  #[test]
  fn column_references() {
    assert_eq!(expr("a"), col("a"));
    assert_eq!(expr("t.a"), qcol("t", "a"));
    assert_eq!(expr(r#""My Col""#), col("My Col"));
    assert_eq!(expr(r#""T"."C""#), qcol("T", "C"));
  }
 
  #[test]
  fn qualified_reference_errors() {
    assert_unexpected_expecting(&parse_err("SELECT t. FROM x"), "column name");
    assert_eof_expecting(&parse_err("SELECT t."), "column name");
  }
 
  #[test]
  fn expression_errors() {
    assert_unexpected_expecting(&parse_err("SELECT * FROM t WHERE ,"), "expression");
    assert_eof_expecting(&parse_err("SELECT * FROM t WHERE (1"), "')'");
    assert_unexpected_expecting(&parse_err("SELECT * FROM t WHERE (1 2)"), "')'");
    assert_eof_expecting(&parse_err("SELECT * FROM t WHERE 1 +"), "expression");
    assert_eof_expecting(&parse_err("SELECT * FROM t WHERE a AND"), "expression");
    assert_eof_expecting(&parse_err("SELECT * FROM t WHERE NOT"), "expression");
  }
 
  #[test]
  fn moderately_nested_parentheses_are_fine() {
    let sql = format!("SELECT {}1{} FROM t", "(".repeat(50), ")".repeat(50));
    assert!(Parser::parse_str(&sql).is_ok());
  }
 
  #[test]
  fn paren_nesting_limit_boundary() {
    let ok = format!("SELECT {}1{} FROM t", "(".repeat(MAX_DEPTH - 1), ")".repeat(MAX_DEPTH - 1));
    assert!(Parser::parse_str(&ok).is_ok(), "{} nested parens should be allowed", MAX_DEPTH - 1);
 
    let too_deep = format!("SELECT {}1{} FROM t", "(".repeat(MAX_DEPTH), ")".repeat(MAX_DEPTH));
    assert_eq!(
      parse_err(&too_deep).kind,
      ParseErrorKind::Unsupported("expression nested too deeply")
    );
  }
 
  #[test]
  fn deeply_nested_parentheses_are_rejected_not_overflowed() {
    let sql = format!("SELECT {}1{} FROM t", "(".repeat(5000), ")".repeat(5000));
    assert_eq!(
      parse_err(&sql).kind,
      ParseErrorKind::Unsupported("expression nested too deeply")
    );
  }
 
  #[test]
  fn deeply_nested_not_is_rejected() {
    let sql = format!("SELECT * FROM t WHERE {}a", "NOT ".repeat(5000));
    assert_eq!(
      parse_err(&sql).kind,
      ParseErrorKind::Unsupported("expression nested too deeply")
    );
    let ok = format!("SELECT * FROM t WHERE {}a", "NOT ".repeat(50));
    assert!(Parser::parse_str(&ok).is_ok());
  }
 
  #[test]
  fn deeply_nested_unary_minus_is_rejected() {
    let sql = format!("SELECT {}a FROM t", "- ".repeat(5000));
    assert_eq!(
      parse_err(&sql).kind,
      ParseErrorKind::Unsupported("expression nested too deeply")
    );
    let ok = format!("SELECT {}a FROM t", "- ".repeat(50));
    assert!(Parser::parse_str(&ok).is_ok());
  }
 
  #[test]
  fn depth_counter_is_restored_after_each_expression() {
    let values = vec!["(1)"; 500].join(", ");
    let sql = format!("INSERT INTO t VALUES ({values})");
    assert!(Parser::parse_str(&sql).is_ok());
  }
 
  #[test]
  fn error_position_tracks_lines() {
    let e1 = parse_err("SELECT * FROM t WHERE ,");
    let e2 = parse_err("SELECT *\nFROM t\nWHERE ,");
    assert_eq!(e2.line, e1.line + 2);
    assert!(e1.col > 0 || e1.col == 0);
  }
 
  #[test]
  fn lex_errors_are_wrapped_and_expose_source() {
    let e = parse_err("SELECT 'unterminated");
    match &e.kind {
      ParseErrorKind::Lex(inner) => {
        assert_eq!(e.line, inner.line);
        assert_eq!(e.col, inner.col);
      }
      other => panic!("expected Lex error, got {other:?}"),
    }
    assert!(e.source().is_some());
    assert!(!e.to_string().is_empty());
  }
 
  #[test]
  fn non_lex_errors_have_no_source() {
    let e = parse_err("SELECT");
    assert!(e.source().is_none());
  }
 
  #[test]
  fn display_messages_include_position_and_detail() {
    let e = ParseError::new(ParseErrorKind::UnexpectedEof { expected: "foo" }, 3, 7);
    assert_eq!(e.to_string(), "unexpected end of input while expecting foo at 3:7");
 
    let e = ParseError::new(
      ParseErrorKind::UnexpectedToken { expected: "foo", found: Token::Semicolon },
      1,
      2,
    );
    let msg = e.to_string();
    assert!(msg.starts_with("expected foo, found "));
    assert!(msg.ends_with("at 1:2"));
 
    let e = ParseError::new(
      ParseErrorKind::InvalidNumber { lexeme: "99".into(), reason: "too big" },
      4,
      5,
    );
    assert_eq!(e.to_string(), "invalid number '99' (too big) at 4:5");
 
    let e = ParseError::new(ParseErrorKind::Unsupported("widgets"), 9, 9);
    assert_eq!(e.to_string(), "unsupported SQL feature: widgets at 9:9");
  }
 
  #[test]
  fn parse_script_can_be_driven_from_prebuilt_tokens() {
    let tokens = Lexer::new("BEGIN; COMMIT").tokenize().unwrap();
    let stmts = Parser::new(tokens).parse_script().unwrap();
    assert_eq!(stmts, vec![Statement::Begin, Statement::Commit]);
  }
 
  #[test]
  fn parser_does_not_run_past_eof() {
    let tokens = Lexer::new("").tokenize().unwrap();
    let mut p = Parser::new(tokens);
    for _ in 0..3 {
      assert!(p.parse_statement().is_err());
    }
  }
 
  #[test]
  fn keywords_are_case_insensitive() {
    assert_eq!(parse_one("sElEcT * fRoM t"), parse_one("SELECT * FROM t"));
  }
 
  #[test]
  fn whitespace_and_newlines_are_insignificant() {
    assert_eq!(
      parse_one("SELECT\n\t*\n  FROM\n t\n WHERE a=1"),
      parse_one("SELECT * FROM t WHERE a = 1")
    );
  }
}
