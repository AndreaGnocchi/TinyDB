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

    if let Some(ident) = self.peek_ident() {
      if self.peek_nth(1).map(|t| &t.token) == Some(&Token::Dot)
        && self.peek_nth(2).map(|t| &t.token) == Some(&Token::Star)
      {
        self.advance(); // ident
        self.advance(); // '.'
        self.advance(); // '*'
        return Ok(SelectItem::QualifiedWildcard(ident));
      }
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
    if self.consume(&Token::As).is_some() {
      Ok(Some(self.expect_ident("alias")?))
    } else if self.is_implicit_alias_start() {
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
    let descending = if self.consume(&Token::Asc).is_some() {
      false
    } else if self.consume(&Token::Desc).is_some() {
      true
    } else {
      false
    };
    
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
