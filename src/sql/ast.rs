use crate::tables::value::{DataType, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
  CreateTable(CreateTableStmt),
  DropTable(DropTableStmt),
  Insert(InsertStmt),
  Select(SelectStmt),
  Update(UpdateStmt),
  Delete(DeleteStmt),
  Begin,
  Commit,
  Rollback,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
  pub if_not_exists: bool,
  pub table: String,
  pub columns: Vec<ColumnDef>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
  pub name: String,
  pub data_type: DataType,
  pub primary_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTableStmt {
  pub if_exists: bool,
  pub table: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
  pub table: String,
  pub columns: Option<Vec<String>>,
  pub rows: Vec<Vec<Expr>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
  pub projection: Vec<SelectItem>,
  pub from: TableRef,
  pub joins: Vec<JoinClause>,
  pub where_clause: Option<Expr>,
  pub order_by: Vec<OrderByItem>,
  pub limit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
  Wildcard,
  QualifiedWildcard(String),
  Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
  pub name: String,
  pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct JoinClause {
  pub join_type: JoinType,
  pub table: TableRef,
  pub on: Expr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinType {
  Inner,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByItem {
  pub expr: Expr,
  pub descending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
  pub table: String,
  pub assignments: Vec<Assignment>,
  pub where_clause: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
  pub column: String,
  pub value: Expr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
  pub table: String,
  pub where_clause: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
  Literal(Value),
  ColumnRef {
    table: Option<String>,
    column: String,
  },
  Unary {
    op: UnaryOp,
    expr: Box<Expr>,
  },
  Binary {
    left: Box<Expr>,
    op: BinaryOp,
    right: Box<Expr>,
  },
  IsNull {
    expr: Box<Expr>,
    negated: bool,
  },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
  Neg, // -x
  Not, // NOT x
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
  // Arithmetic
  Add,
  Sub,
  Mul,
  Div,
  Mod,

  // Comparison
  Eq,
  NotEq,
  Lt,
  LtEq,
  Gt,
  GtEq,

  // Logical
  And,
  Or,
}
