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

#[cfg(test)]
mod tests {
  use super::*;
  use Token::*;

  fn lex(sql: &str) -> Vec<SpannedToken> {
    Lexer::new(sql).tokenize().unwrap_or_else(|e| panic!("lex error for {sql:?}: {e}"))
  }

  fn toks(sql: &str) -> Vec<Token> {
    let mut out: Vec<Token> = lex(sql).into_iter().map(|t| t.token).collect();
    assert_eq!(out.pop(), Some(Eof), "tokenize must end with Eof: {sql:?}");
    out
  }

  fn lexemes(sql: &str) -> Vec<String> {
    let mut out: Vec<String> = lex(sql).into_iter().map(|t| t.lexeme).collect();
    assert_eq!(out.pop().as_deref(), Some(""));
    out
  }

  fn err(sql: &str) -> LexError {
    match Lexer::new(sql).tokenize() {
      Err(e) => e,
      Ok(t) => panic!("expected an error for {sql:?}, got {t:?}"),
    }
  }

  fn id(s: &str) -> Token {
    Ident(s.to_string())
  }

  fn int(s: &str) -> Token {
    IntLiteral(s.to_string())
  }

  fn float(s: &str) -> Token {
    FloatLiteral(s.to_string())
  }

  fn string(s: &str) -> Token {
    StringLiteral(s.to_string())
  }

  fn quoted(s: &str) -> Token {
    QuotedIdent(s.to_string())
  }

  #[test]
  fn empty_input_is_just_eof() {
    assert_eq!(
      lex(""),
      vec![SpannedToken { token: Eof, lexeme: String::new(), line: 1, col: 1 }]
    );
  }

  #[test]
  fn whitespace_and_comments_alone_are_just_eof() {
    for sql in ["   \t\r\n  ", "-- only a comment", "/* only a comment */", "-- a\n/* b */\n-- c\n"] {
      assert_eq!(toks(sql), vec![], "{sql:?}");
    }
  }

  #[test]
  fn eof_is_repeatable_and_positioned_at_the_end() {
    let mut lexer = Lexer::new("a\n  ");
    assert_eq!(lexer.next_token().unwrap().token, id("a"));
    for _ in 0..3 {
      let eof = lexer.next_token().unwrap();
      assert_eq!((eof.token, eof.lexeme.as_str(), eof.line, eof.col), (Eof, "", 2, 3));
    }
  }

  #[test]
  fn keywords_are_case_insensitive_and_keep_their_spelling_in_the_lexeme() {
    assert_eq!(toks("select SELECT SeLeCt"), vec![Select; 3]);
    assert_eq!(lexemes("select SELECT SeLeCt"), ["select", "SELECT", "SeLeCt"]);
  }

  #[test]
  fn every_keyword_is_recognised() {
    let cases = [
      ("CREATE", Create), ("DROP", Drop), ("TABLE", Table), ("INSERT", Insert), ("INTO", Into),
      ("VALUES", Values), ("SELECT", Select), ("FROM", From), ("WHERE", Where), ("ORDER", Order),
      ("BY", By), ("ASC", Asc), ("DESC", Desc), ("LIMIT", Limit), ("UPDATE", Update), ("SET", Set),
      ("DELETE", Delete), ("BEGIN", Begin), ("COMMIT", Commit), ("ROLLBACK", Rollback),
      ("JOIN", Join), ("INNER", Inner), ("LEFT", Left), ("RIGHT", Right), ("FULL", Full),
      ("OUTER", Outer), ("CROSS", Cross), ("ON", On), ("AND", And), ("OR", Or), ("NOT", Not),
      ("IS", Is), ("AS", As), ("INT", IntType), ("INTEGER", IntType), ("TEXT", TextType),
      ("FLOAT", FloatType), ("BOOL", BoolType), ("BOOLEAN", BoolType), ("NULL", Null),
      ("TRUE", BoolLiteral(true)), ("FALSE", BoolLiteral(false)), ("PRIMARY", Primary),
      ("KEY", Key), ("UNIQUE", Unique), ("DEFAULT", Default),
    ];
    for (word, want) in cases {
      assert_eq!(toks(word), vec![want.clone()], "{word}");
      assert_eq!(toks(&word.to_lowercase()), vec![want], "{word} lowercase");
    }
  }

  #[test]
  fn identifiers_keep_their_case() {
    assert_eq!(toks("Users _tmp col_1 x9 A"), vec![id("Users"), id("_tmp"), id("col_1"), id("x9"), id("A")]);
  }

  #[test]
  fn keyword_prefixes_and_suffixes_are_identifiers() {
    assert_eq!(toks("selecting fromage _select select1 tablet"), vec![
      id("selecting"), id("fromage"), id("_select"), id("select1"), id("tablet"),
    ]);
  }

  #[test]
  fn non_ascii_letters_are_not_identifier_characters() {
    let e = err("café");
    assert_eq!(e.kind, LexErrorKind::UnexpectedChar { ch: 'é' });
    assert_eq!((e.line, e.col), (1, 4));
  }

  #[test]
  fn integers_and_floats() {
    assert_eq!(toks("0 42 007 123456789012345678901234567890"), vec![
      int("0"), int("42"), int("007"), int("123456789012345678901234567890"),
    ]);
    assert_eq!(toks("1.5 0.25 10.00"), vec![float("1.5"), float("0.25"), float("10.00")]);
  }

  #[test]
  fn a_dot_needs_digits_on_both_sides_to_make_a_float() {
    assert_eq!(toks("1."), vec![int("1"), Dot]);
    assert_eq!(toks(".5"), vec![Dot, int("5")]);
    assert_eq!(toks("1..2"), vec![int("1"), Dot, Dot, int("2")]);
    assert_eq!(toks("1.5.2"), vec![float("1.5"), Dot, int("2")]);
    assert_eq!(toks("t.c"), vec![id("t"), Dot, id("c")]);
  }

  #[test]
  fn signs_are_separate_tokens() {
    assert_eq!(toks("-5"), vec![Minus, int("5")]);
    assert_eq!(toks("+1.5"), vec![Plus, float("1.5")]);
    assert_eq!(toks("1-2"), vec![int("1"), Minus, int("2")]);
  }

  #[test]
  fn numbers_glued_to_letters_are_invalid() {
    for (sql, lexeme) in [("12abc", "12abc"), ("1e5", "1e5"), ("1.5x", "1.5x"), ("1_000", "1_000"), ("0x1F", "0x1F")] {
      let e = err(sql);
      assert_eq!(e.kind, LexErrorKind::InvalidNumber { lexeme: lexeme.into() }, "{sql}");
      assert_eq!((e.line, e.col), (1, 1));
    }
  }

  #[test]
  fn invalid_number_reports_its_own_position() {
    let e = err("SELECT 1,\n  9z");
    assert_eq!(e.kind, LexErrorKind::InvalidNumber { lexeme: "9z".into() });
    assert_eq!((e.line, e.col), (2, 3));
  }

  #[test]
  fn string_literals() {
    assert_eq!(toks("'hello' '' 'a b'"), vec![string("hello"), string(""), string("a b")]);
    assert_eq!(lexemes("'hello' ''"), ["'hello'", "''"]);
  }

  #[test]
  fn doubled_quotes_are_escapes() {
    assert_eq!(toks("'it''s'"), vec![string("it's")]);
    assert_eq!(toks("''''"), vec![string("'")]);
    assert_eq!(toks("'''a'''"), vec![string("'a'")]);
    assert_eq!(toks("'a''''b'"), vec![string("a''b")]);
    assert_eq!(lexemes("'it''s'"), ["'it''s'"]);
    assert_eq!(toks("\"a\"\"b\""), vec![quoted("a\"b")]);
  }

  #[test]
  fn quote_characters_of_the_other_kind_need_no_escape() {
    assert_eq!(toks("'say \"hi\"'"), vec![string("say \"hi\"")]);
    assert_eq!(toks("\"it's\""), vec![quoted("it's")]);
  }

  #[test]
  fn strings_keep_unicode_comments_and_newlines_verbatim() {
    assert_eq!(toks("'héllo 日本 🎉'"), vec![string("héllo 日本 🎉")]);
    assert_eq!(toks("'-- not a comment /* nor this */'"), vec![string("-- not a comment /* nor this */")]);
    assert_eq!(toks("'line1\nline2'"), vec![string("line1\nline2")]);
  }

  #[test]
  fn quoted_identifiers_are_never_keywords() {
    assert_eq!(toks("\"select\" \"My Col\" \"\""), vec![quoted("select"), quoted("My Col"), quoted("")]);
    assert_eq!(lexemes("\"select\""), ["\"select\""]);
  }

  #[test]
  fn unterminated_strings_and_identifiers_report_where_they_started() {
    let e = err("SELECT 'abc");
    assert_eq!((e.kind, e.line, e.col), (LexErrorKind::UnterminatedString, 1, 8));

    let e = err("SELECT\n  \"abc");
    assert_eq!((e.kind, e.line, e.col), (LexErrorKind::UnterminatedQuotedIdent, 2, 3));

    assert_eq!(err("'abc''").kind, LexErrorKind::UnterminatedString);
    assert_eq!(err("'").kind, LexErrorKind::UnterminatedString);
    assert_eq!(err("\"").kind, LexErrorKind::UnterminatedQuotedIdent);
  }

  #[test]
  fn a_multi_line_string_moves_the_line_counter() {
    let t = lex("'a\nb\nc' x");
    assert_eq!((t[0].line, t[0].col), (1, 1));
    assert_eq!((t[1].line, t[1].col), (3, 4));
  }

  #[test]
  fn operators_and_punctuation() {
    assert_eq!(
      toks("= != <> < <= > >= + - * / % ( ) , ; ."),
      vec![Eq, NotEq, NotEq, Lt, LtEq, Gt, GtEq, Plus, Minus, Star, Slash, Percent, LParen, RParen, Comma, Semicolon, Dot]
    );
    assert_eq!(lexemes("!= <> <="), ["!=", "<>", "<="]);
  }

  #[test]
  fn operators_match_greedily_without_spaces() {
    assert_eq!(toks("a<=b"), vec![id("a"), LtEq, id("b")]);
    assert_eq!(toks("a<>b"), vec![id("a"), NotEq, id("b")]);
    assert_eq!(toks("a>=b"), vec![id("a"), GtEq, id("b")]);
    assert_eq!(toks("<=>"), vec![LtEq, Gt]);
    assert_eq!(toks("=="), vec![Eq, Eq]);
    assert_eq!(toks("=>"), vec![Eq, Gt]);
    assert_eq!(toks("< >"), vec![Lt, Gt]);
    assert_eq!(toks("(*)"), vec![LParen, Star, RParen]);
  }

  #[test]
  fn a_lone_bang_is_an_error() {
    for sql in ["!", "! =", "!<", "a ! b"] {
      assert!(matches!(err(sql).kind, LexErrorKind::UnexpectedChar { ch: '!' }), "{sql}");
    }
  }

  #[test]
  fn unexpected_characters() {
    for (sql, ch) in [("@", '@'), ("#", '#'), ("$1", '$'), ("a & b", '&'), ("[", '['), ("`x`", '`'), ("\u{0B}", '\u{0B}'), ("日", '日'), ("🎉", '🎉')] {
      assert_eq!(err(sql).kind, LexErrorKind::UnexpectedChar { ch }, "{sql:?}");
    }
  }

  #[test]
  fn unexpected_character_position_counts_characters_not_bytes() {
    let e = err("'é' @");
    assert_eq!((e.line, e.col), (1, 5));
    let e = err("日本 @");
    assert_eq!(e.kind, LexErrorKind::UnexpectedChar { ch: '日' });
    assert_eq!((e.line, e.col), (1, 1));
  }

  #[test]
  fn lexer_can_continue_after_an_unexpected_character() {
    let mut lexer = Lexer::new("a @ b 日 c");
    assert_eq!(lexer.next_token().unwrap().token, id("a"));
    assert!(lexer.next_token().is_err());
    assert_eq!(lexer.next_token().unwrap().token, id("b"));
    assert!(lexer.next_token().is_err());
    let c = lexer.next_token().unwrap();
    assert_eq!((c.token, c.col), (id("c"), 9));
    assert_eq!(lexer.next_token().unwrap().token, Eof);
  }

  #[test]
  fn line_comments_run_to_the_end_of_the_line() {
    assert_eq!(toks("a -- b c\nd"), vec![id("a"), id("d")]);
    assert_eq!(toks("a --b\r\nd"), vec![id("a"), id("d")]);
    assert_eq!(toks("a -- no newline at eof"), vec![id("a")]);
    assert_eq!(toks("a ---- b\nc"), vec![id("a"), id("c")]);
    assert_eq!(toks("1--2"), vec![int("1")]);
  }

  #[test]
  fn a_single_dash_is_still_minus() {
    assert_eq!(toks("a - b"), vec![id("a"), Minus, id("b")]);
    assert_eq!(toks("a - -b"), vec![id("a"), Minus, Minus, id("b")]);
  }

  #[test]
  fn block_comments() {
    assert_eq!(toks("a /* x */ b"), vec![id("a"), id("b")]);
    assert_eq!(toks("a/**/b"), vec![id("a"), id("b")]);
    assert_eq!(toks("a /* -- inside */ b"), vec![id("a"), id("b")]);
    assert_eq!(toks("a /* 'unterminated string inside */ b"), vec![id("a"), id("b")]);
    assert_eq!(toks("/* a */ /* b */ c"), vec![id("c")]);
    assert_eq!(toks("/***/ x"), vec![id("x")]);
  }

  #[test]
  fn block_comments_do_not_nest() {
    assert_eq!(toks("/* /* */ */"), vec![Star, Slash]);
  }

  #[test]
  fn division_is_not_a_comment() {
    assert_eq!(toks("a / b * c"), vec![id("a"), Slash, id("b"), Star, id("c")]);
    assert_eq!(toks("a/b"), vec![id("a"), Slash, id("b")]);
  }

  #[test]
  fn unterminated_block_comment_reports_its_start() {
    let e = err("a\n  /* never closed\nmore");
    assert_eq!((e.kind, e.line, e.col), (LexErrorKind::UnterminatedBlockComment, 2, 3));
    assert_eq!(err("/*").kind, LexErrorKind::UnterminatedBlockComment);
    assert_eq!(err("/*/").kind, LexErrorKind::UnterminatedBlockComment);
  }

  #[test]
  fn whitespace_kinds() {
    assert_eq!(toks("a\tb\rc\nd\x0Ce"), vec![id("a"), id("b"), id("c"), id("d"), id("e")]);
  }

  #[test]
  fn tokens_carry_line_column_and_lexeme() {
    let t = lex("SELECT a,\n  b\nFROM t;");
    let got: Vec<_> = t.iter().map(|t| (t.lexeme.as_str(), t.line, t.col)).collect();
    assert_eq!(got, [
      ("SELECT", 1, 1), ("a", 1, 8), (",", 1, 9), ("b", 2, 3), ("FROM", 3, 1), ("t", 3, 6), (";", 3, 7), ("", 3, 8),
    ]);
  }

  #[test]
  fn crlf_counts_as_one_line_break() {
    let t = lex("a\r\nb\r\n\r\nc");
    let lines: Vec<_> = t.iter().map(|t| (t.line, t.col)).collect();
    assert_eq!(&lines[..3], &[(1, 1), (2, 1), (4, 1)]);
  }

  #[test]
  fn columns_count_characters_after_multibyte_text() {
    let t = lex("'日本' x \"é\" y");
    assert_eq!((t[1].token.clone(), t[1].col), (id("x"), 6));
    assert_eq!((t[3].token.clone(), t[3].col), (id("y"), 12));
  }

  #[test]
  fn comments_advance_lines_and_columns() {
    let t = lex("/* a\nb */ x -- c\n  y");
    assert_eq!((t[0].line, t[0].col), (2, 6));
    assert_eq!((t[1].line, t[1].col), (3, 3));
  }

  #[test]
  fn tabs_count_as_one_column() {
    assert_eq!(lex("\t\tx")[0].col, 3);
  }

  #[test]
  fn create_table_statement() {
    assert_eq!(
      toks("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT UNIQUE DEFAULT 'x', ok BOOL, score FLOAT);"),
      vec![
        Create, Table, id("users"), LParen,
        id("id"), IntType, Primary, Key, Comma,
        id("name"), TextType, Unique, Default, string("x"), Comma,
        id("ok"), BoolType, Comma,
        id("score"), FloatType, RParen, Semicolon,
      ]
    );
  }

  #[test]
  fn select_with_joins_and_expressions() {
    assert_eq!(
      toks("select u.name, o.total*1.5 from users as u left outer join orders o on u.id=o.uid where o.total>=10 and not u.banned is null order by 1 desc limit 5"),
      vec![
        Select, id("u"), Dot, id("name"), Comma, id("o"), Dot, id("total"), Star, float("1.5"),
        From, id("users"), As, id("u"), Left, Outer, Join, id("orders"), id("o"), On,
        id("u"), Dot, id("id"), Eq, id("o"), Dot, id("uid"),
        Where, id("o"), Dot, id("total"), GtEq, int("10"), And, Not, id("u"), Dot, id("banned"), Is, Null,
        Order, By, int("1"), Desc, Limit, int("5"),
      ]
    );
  }

  #[test]
  fn dml_and_transactions() {
    assert_eq!(
      toks("BEGIN; INSERT INTO t VALUES (1, 'a', NULL, TRUE); UPDATE t SET a = a + 1; DELETE FROM t; DROP TABLE t; COMMIT; ROLLBACK;"),
      vec![
        Begin, Semicolon, Insert, Into, id("t"), Values, LParen, int("1"), Comma, string("a"), Comma, Null, Comma, BoolLiteral(true), RParen, Semicolon,
        Update, id("t"), Set, id("a"), Eq, id("a"), Plus, int("1"), Semicolon,
        Delete, From, id("t"), Semicolon, Drop, Table, id("t"), Semicolon, Commit, Semicolon, Rollback, Semicolon,
      ]
    );
  }

  #[test]
  fn tokenize_stops_at_the_first_error() {
    assert_eq!(err("SELECT 1 @ 2 'unterminated").kind, LexErrorKind::UnexpectedChar { ch: '@' });
  }

  #[test]
  fn error_messages_include_the_position() {
    let msg = |sql: &str| err(sql).to_string();
    assert_eq!(msg("'a"), "unterminated string literal at 1:1");
    assert_eq!(msg("\n\"a"), "unterminated quoted identifier at 2:1");
    assert_eq!(msg("/*"), "unterminated block comment at 1:1");
    assert_eq!(msg("1a"), "invalid numeric literal '1a' at 1:1");
    assert_eq!(msg(" @"), "unexpected character '@' at 1:2");
    let boxed: Box<dyn Error> = Box::new(err("@"));
    assert!(boxed.source().is_none());
  }

  #[test]
  fn random_input_never_panics_and_tokens_stay_in_order() {
    const PIECES: &[&str] = &[
      "select", "FROM", "x", "_y", "1", "2.5", "3.", ".", "1e", "'", "''", "\"", "\"\"", "-", "--", "/", "*", "/*", "*/",
      " ", "\n", "\r\n", "\t", "=", "!", "<", ">", "(", ")", ",", ";", "é", "日", "🎉", "@", "abc'def", "TRUE",
    ];
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = |n: usize| {
      x ^= x << 13;
      x ^= x >> 7;
      x ^= x << 17;
      (x % n as u64) as usize
    };

    let (mut oks, mut errs) = (0, 0);
    for _ in 0..20_000 {
      let sql: String = (0..next(14)).map(|_| PIECES[next(PIECES.len())]).collect();

      match Lexer::new(&sql).tokenize() {
        Ok(tokens) => {
          oks += 1;
          assert_eq!(tokens.last().map(|t| &t.token), Some(&Eof), "{sql:?}");
          assert_eq!(tokens.iter().filter(|t| t.token == Eof).count(), 1, "{sql:?}");

          let mut prev = (1, 1);
          for t in &tokens {
            assert!((t.line, t.col) >= prev, "positions went backwards in {sql:?}");
            prev = (t.line, t.col);
            assert_eq!(t.lexeme.is_empty(), t.token == Eof, "{sql:?} {t:?}");
            assert!(sql.contains(&t.lexeme), "lexeme {:?} is not in {sql:?}", t.lexeme);
            if let Ident(name) = &t.token {
              assert_eq!(name, &t.lexeme);
            }
          }
        }
        Err(e) => {
          errs += 1;
          assert!(e.line >= 1 && e.col >= 1, "{sql:?}");
          let _ = e.to_string();
        }
      }
    }
    assert!(oks > 1000 && errs > 1000, "generator should produce both outcomes ({oks} ok, {errs} err)");
  }

  #[test]
  fn every_prefix_of_a_statement_lexes_or_errors_cleanly() {
    let sql = "SELECT 'it''s', \"q\"\"x\", 1.5 /* c */ FROM t -- end\n WHERE a<>b AND 日";
    for end in (0..=sql.len()).filter(|i| sql.is_char_boundary(*i)) {
      let _ = Lexer::new(&sql[..end]).tokenize();
    }
  }
}
