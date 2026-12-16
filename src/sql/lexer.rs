use std::{error::Error, fmt};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
  // DDL / Transaction / DML Keywords
  Create,
  Drop,
  Table,
  Insert,
  Into,
  Values,
  Select,
  From,
  Where,
  Order,
  By,
  Asc,
  Desc,
  Limit,
  Update,
  Set,
  Delete,
  Begin,
  Commit,
  Rollback,

  // JOIN & Logical Keywords
  Join,
  Inner,
  Left,
  Right,
  Full,
  Outer,
  Cross,
  On,
  And,
  Or,
  Not,
  Is,
  As,

  // Column Types & Constraints (INT, TEXT, FLOAT, BOOL, NULL)
  IntType,
  TextType,
  FloatType,
  BoolType,
  Null,
  Primary,
  Key,
  Unique,
  Default,

  // Literals & Identifiers
  Ident(String),
  QuotedIdent(String),
  StringLiteral(String),
  IntLiteral(String),
  FloatLiteral(String),
  BoolLiteral(bool),

  // Operators
  Eq,      // =
  NotEq,   // != or <>
  Lt,      // <
  LtEq,    // <=
  Gt,      // >
  GtEq,    // >=
  Plus,    // +
  Minus,   // -
  Star,    // *
  Slash,   // /
  Percent, // %

  // Punctuation
  LParen,    // (
  RParen,    // )
  Comma,     // ,
  Semicolon, // ;
  Dot,       // .

  Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpannedToken {
  pub token: Token,
  pub lexeme: String,
  pub line: usize,
  pub col: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LexErrorKind {
  UnterminatedString,
  UnterminatedQuotedIdent,
  UnterminatedBlockComment,
  InvalidNumber { lexeme: String },
  UnexpectedChar { ch: char },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexError {
  pub kind: LexErrorKind,
  pub line: usize,
  pub col: usize,
}

impl LexError {
  pub fn new(kind: LexErrorKind, line: usize, col: usize) -> Self {
    Self { kind, line, col }
  }
}

pub type Result<T> = std::result::Result<T, LexError>;

impl fmt::Display for LexError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.kind {
      LexErrorKind::UnterminatedString => {
        write!(f, "unterminated string literal at {}:{}", self.line, self.col)
      }
      LexErrorKind::UnterminatedQuotedIdent => {
        write!(f, "unterminated quoted identifier at {}:{}", self.line, self.col)
      }
      LexErrorKind::UnterminatedBlockComment => {
        write!(f, "unterminated block comment at {}:{}", self.line, self.col)
      }
      LexErrorKind::InvalidNumber { lexeme } => {
        write!(f, "invalid numeric literal '{lexeme}' at {}:{}", self.line, self.col)
      }
      LexErrorKind::UnexpectedChar { ch } => {
        write!(f, "unexpected character '{ch}' at {}:{}", self.line, self.col)
      }
    }
  }
}

impl Error for LexError {}

pub struct Lexer<'a> {
  input: &'a str,
  bytes: &'a [u8],
  pos: usize,
  line: usize,
  col: usize,
}

impl<'a> Lexer<'a> {
  pub fn new(input: &'a str) -> Self {
    Self {
      input,
      bytes: input.as_bytes(),
      pos: 0,
      line: 1,
      col: 1,
    }
  }

  pub fn tokenize(mut self) -> Result<Vec<SpannedToken>> {
    let mut tokens = Vec::new();
    loop {
      let tok = self.next_token()?;
      let is_eof = matches!(tok.token, Token::Eof);
      tokens.push(tok);
      if is_eof {
        break;
      }
    }

    Ok(tokens)
  }

  pub fn next_token(&mut self) -> Result<SpannedToken> {
    self.skip_whitespace_and_comments()?;

    let start_pos = self.pos;
    let start_line = self.line;
    let start_col = self.col;

    let Some(&b) = self.bytes.get(self.pos) else {
      return Ok(SpannedToken {
        token: Token::Eof,
        lexeme: String::new(),
        line: start_line,
        col: start_col,
      });
    };

    if is_ident_start(b) {
      while let Some(&c) = self.bytes.get(self.pos) {
        if is_ident_continue(c) {
          self.advance();
        } else {
          break;
        }
      }

      let lexeme = self.input[start_pos..self.pos].to_string();
      let token = keyword_or_ident(&lexeme);
      return Ok(SpannedToken {
        token,
        lexeme,
        line: start_line,
        col: start_col,
      });
    }

    if b == b'"' {
      let Some(value) = self.read_quoted(b'"') else {
        return Err(LexError::new(
          LexErrorKind::UnterminatedQuotedIdent,
          start_line,
          start_col,
        ));
      };
      let lexeme = self.input[start_pos..self.pos].to_string();
      return Ok(SpannedToken {
        token: Token::QuotedIdent(value),
        lexeme,
        line: start_line,
        col: start_col,
      });
    }

    if b == b'\'' {
      let Some(value) = self.read_quoted(b'\'') else {
        return Err(LexError::new(
          LexErrorKind::UnterminatedString,
          start_line,
          start_col,
        ));
      };
      let lexeme = self.input[start_pos..self.pos].to_string();
      return Ok(SpannedToken {
        token: Token::StringLiteral(value),
        lexeme,
        line: start_line,
        col: start_col,
      });
    }

    if b.is_ascii_digit() {
      let mut is_float = false;
      while let Some(&c) = self.bytes.get(self.pos) {
        if c.is_ascii_digit() {
          self.advance();
        } else {
          break;
        }
      }

      if self.bytes.get(self.pos) == Some(&b'.')
        && self.bytes.get(self.pos + 1).is_some_and(|d| d.is_ascii_digit())
      {
        is_float = true;
        self.advance(); // consume '.'
        while let Some(&c) = self.bytes.get(self.pos) {
          if c.is_ascii_digit() {
            self.advance();
          } else {
            break;
          }
        }
      }

      if self.bytes.get(self.pos).is_some_and(|&c| is_ident_continue(c)) {
        while let Some(&c) = self.bytes.get(self.pos) {
          if is_ident_continue(c) {
            self.advance();
          } else {
            break;
          }
        }
        let lexeme = self.input[start_pos..self.pos].to_string();
        return Err(LexError::new(
          LexErrorKind::InvalidNumber { lexeme },
          start_line,
          start_col,
        ));
      }

      let lexeme = self.input[start_pos..self.pos].to_string();
      let token = if is_float {
        Token::FloatLiteral(lexeme.clone())
      } else {
        Token::IntLiteral(lexeme.clone())
      };
      return Ok(SpannedToken {
        token,
        lexeme,
        line: start_line,
        col: start_col,
      });
    }

    let token = match b {
      b'=' => {
        self.advance();
        Token::Eq
      }
      b'!' if self.bytes.get(self.pos + 1) == Some(&b'=') => {
        self.advance();
        self.advance();
        Token::NotEq
      }
      b'<' => {
        self.advance();
        match self.bytes.get(self.pos) {
          Some(&b'=') => {
            self.advance();
            Token::LtEq
          }
          Some(&b'>') => {
            self.advance();
            Token::NotEq
          }
          _ => Token::Lt,
        }
      }
      b'>' => {
        self.advance();
        if self.bytes.get(self.pos) == Some(&b'=') {
          self.advance();
          Token::GtEq
        } else {
          Token::Gt
        }
      }
      b'+' => {
        self.advance();
        Token::Plus
      }
      b'-' => {
        self.advance();
        Token::Minus
      }
      b'*' => {
        self.advance();
        Token::Star
      }
      b'/' => {
        self.advance();
        Token::Slash
      }
      b'%' => {
        self.advance();
        Token::Percent
      }
      b'(' => {
        self.advance();
        Token::LParen
      }
      b')' => {
        self.advance();
        Token::RParen
      }
      b',' => {
        self.advance();
        Token::Comma
      }
      b';' => {
        self.advance();
        Token::Semicolon
      }
      b'.' => {
        self.advance();
        Token::Dot
      }
      _ => {
        let ch = self.input[self.pos..]
          .chars()
          .next()
          .expect("non-empty remaining input");
        for _ in 0..ch.len_utf8() {
          self.advance();
        }
        return Err(LexError::new(
          LexErrorKind::UnexpectedChar { ch },
          start_line,
          start_col,
        ));
      }
    };

    let lexeme = self.input[start_pos..self.pos].to_string();
    Ok(SpannedToken {
      token,
      lexeme,
      line: start_line,
      col: start_col,
    })
  }

  fn read_quoted(&mut self, quote: u8) -> Option<String> {
    self.advance(); // consume opening quote
    let mut value = String::new();
    let mut seg_start = self.pos;

    while let Some(&c) = self.bytes.get(self.pos) {
      if c == quote {
        value.push_str(&self.input[seg_start..self.pos]);
        self.advance();
        if self.bytes.get(self.pos) == Some(&quote) {
          value.push(quote as char);
          self.advance();
          seg_start = self.pos;
        } else {
          return Some(value);
        }
      } else {
        self.advance();
      }
    }

    None
  }

  fn skip_whitespace_and_comments(&mut self) -> Result<()> {
    loop {
      while let Some(&c) = self.bytes.get(self.pos) {
        if c.is_ascii_whitespace() {
          self.advance();
        } else {
          break;
        }
      }

      if self.bytes.get(self.pos) == Some(&b'-') && self.bytes.get(self.pos + 1) == Some(&b'-') {
        self.advance();
        self.advance();
        while let Some(&c) = self.bytes.get(self.pos) {
          self.advance();
          if c == b'\n' {
            break;
          }
        }
        continue;
      }

      if self.bytes.get(self.pos) == Some(&b'/') && self.bytes.get(self.pos + 1) == Some(&b'*') {
        let err_line = self.line;
        let err_col = self.col;
        self.advance();
        self.advance();
        let mut closed = false;
        while self.pos < self.bytes.len() {
          if self.bytes[self.pos] == b'*' && self.bytes.get(self.pos + 1) == Some(&b'/') {
            self.advance();
            self.advance();
            closed = true;
            break;
          }
          self.advance();
        }
        if !closed {
          return Err(LexError::new(
            LexErrorKind::UnterminatedBlockComment,
            err_line,
            err_col,
          ));
        }
        continue;
      }

      break;
    }
    Ok(())
  }

  fn advance(&mut self) {
    if let Some(&b) = self.bytes.get(self.pos) {
      self.pos += 1;
      if b == b'\n' {
        self.line += 1;
        self.col = 1;
      } else if (b & 0xC0) != 0x80 {
        self.col += 1;
      }
    }
  }
}

fn is_ident_start(b: u8) -> bool {
  b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
  b.is_ascii_alphanumeric() || b == b'_'
}

fn keyword_or_ident(lexeme: &str) -> Token {
  match lexeme.to_ascii_uppercase().as_str() {
    "CREATE" => Token::Create,
    "DROP" => Token::Drop,
    "TABLE" => Token::Table,
    "INSERT" => Token::Insert,
    "INTO" => Token::Into,
    "VALUES" => Token::Values,
    "SELECT" => Token::Select,
    "FROM" => Token::From,
    "WHERE" => Token::Where,
    "ORDER" => Token::Order,
    "BY" => Token::By,
    "ASC" => Token::Asc,
    "DESC" => Token::Desc,
    "LIMIT" => Token::Limit,
    "UPDATE" => Token::Update,
    "SET" => Token::Set,
    "DELETE" => Token::Delete,
    "BEGIN" => Token::Begin,
    "COMMIT" => Token::Commit,
    "ROLLBACK" => Token::Rollback,

    "JOIN" => Token::Join,
    "INNER" => Token::Inner,
    "LEFT" => Token::Left,
    "RIGHT" => Token::Right,
    "FULL" => Token::Full,
    "OUTER" => Token::Outer,
    "CROSS" => Token::Cross,
    "ON" => Token::On,
    "AND" => Token::And,
    "OR" => Token::Or,
    "NOT" => Token::Not,
    "IS" => Token::Is,
    "AS" => Token::As,

    "INT" | "INTEGER" => Token::IntType,
    "TEXT" => Token::TextType,
    "FLOAT" => Token::FloatType,
    "BOOL" | "BOOLEAN" => Token::BoolType,
    "NULL" => Token::Null,
    "TRUE" => Token::BoolLiteral(true),
    "FALSE" => Token::BoolLiteral(false),
    "PRIMARY" => Token::Primary,
    "KEY" => Token::Key,
    "UNIQUE" => Token::Unique,
    "DEFAULT" => Token::Default,

    _ => Token::Ident(lexeme.to_string()),
  }
}
