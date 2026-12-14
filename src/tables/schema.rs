use std::{collections::HashSet, fmt};

use crate::{storage::btree::MAX_VALUE_LEN, tables::value::DataType};

const MAX_COLUMNS: usize = 128;
const MAX_NAME_LEN: usize = 64;
const ROOT_PAGE_LEN: usize = 8;

#[derive(Debug, PartialEq, Eq)]
pub enum SchemaError {
  EmptyColumns,
  DuplicateColumn { name: String },
  MissingPrimaryKey,
  MultiplePrimaryKeys,
  InvalidPrimaryKeyType { ty: DataType },
  TooManyColumns { count: usize, max: usize },
  ColumnNameTooLong { name: String, len: usize, max: usize },
  CorruptEncoding(&'static str),
  SchemaTooLarge { len: usize, max: usize },
  EmptyColumnName,
}

impl fmt::Display for SchemaError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      SchemaError::EmptyColumns => write!(f, "schema must contain at least one column"),
      SchemaError::DuplicateColumn { name } => {
        write!(f, "duplicate column name (case-insensitive): {name}")
      }
      SchemaError::MissingPrimaryKey => {
        write!(f, "schema must define a primary key column")
      }
      SchemaError::MultiplePrimaryKeys => {
        write!(f, "schema cannot define more than one primary key column")
      }
      SchemaError::InvalidPrimaryKeyType { ty } => {
        write!(f, "unsupported primary key type: {ty} (expected INTEGER or TEXT)")
      }
      SchemaError::TooManyColumns { count, max } => {
        write!(f, "column count {count} exceeds maximum of {max}")
      }
      SchemaError::ColumnNameTooLong { name, len, max } => {
        write!(
          f,
          "column name '{name}' length of {len} bytes exceeds maximum of {max}"
        )
      }
      SchemaError::CorruptEncoding(reason) => write!(f, "corrupt schema encoding: {reason}"),
      SchemaError::SchemaTooLarge { len, max } => {
        write!(f, "encoded schema with root page ({len} bytes) exceeds max value size of {max} bytes")
      }
      SchemaError::EmptyColumnName => write!(f, "column name cannot be empty"),
    }
  }
}

pub type Result<T> = std::result::Result<T, SchemaError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
  pub name: String,
  pub ty: DataType,
  pub primary_key: bool,
}

impl Column {
  pub fn new(name: String, ty: DataType, primary_key: bool) -> Self {
    Self {
      name,
      ty,
      primary_key,
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
  columns: Vec<Column>,
  pk_idx: usize,
}

impl Schema {
  fn encoded_len(columns: &[Column]) -> usize {
    2 + columns.iter().map(|c| 2 + c.name.len() + 2).sum::<usize>()
  }
  
  pub fn new(columns: Vec<Column>) -> Result<Self> {
    if columns.is_empty() {
      return Err(SchemaError::EmptyColumns);
    }

    if columns.len() > MAX_COLUMNS {
      return Err(SchemaError::TooManyColumns {
        count: columns.len(),
        max: MAX_COLUMNS,
      });
    }

    let mut seen_names = HashSet::with_capacity(columns.len());
    let mut pk_idx: Option<usize> = None;

    for (idx, col) in columns.iter().enumerate() {
      if col.name.len() > MAX_NAME_LEN {
        return Err(SchemaError::ColumnNameTooLong {
          name: col.name.clone(),
          len: col.name.len(),
          max: MAX_NAME_LEN,
        });
      }
      if col.name.is_empty() {
        return Err(SchemaError::EmptyColumnName);
      }

      let normalized = col.name.to_ascii_lowercase();
      if !seen_names.insert(normalized) {
        return Err(SchemaError::DuplicateColumn { name: col.name.clone() });
      }

      if col.primary_key {
        if pk_idx.is_some() {
          return Err(SchemaError::MultiplePrimaryKeys);
        }
        match col.ty {
          DataType::Int | DataType::Text => {}
          ty => return Err(SchemaError::InvalidPrimaryKeyType { ty }),
        }
        pk_idx = Some(idx);
      }
    }

    let len = Self::encoded_len(&columns) + ROOT_PAGE_LEN;
    if len > MAX_VALUE_LEN {
      return Err(SchemaError::SchemaTooLarge { len, max: MAX_VALUE_LEN });
    }
    
    let pk_idx = pk_idx.ok_or(SchemaError::MissingPrimaryKey)?;

    Ok(Self { columns, pk_idx })
  }

  pub fn columns(&self) -> &[Column] {
    &self.columns
  }

  pub fn pk_index(&self) -> usize {
    self.pk_idx
  }

  pub fn pk_column(&self) -> &Column {
    &self.columns[self.pk_idx]
  }

  pub fn pk_type(&self) -> DataType {
    self.columns[self.pk_idx].ty
  }

  pub fn value_types(&self) -> Vec<DataType> {
    self
      .columns
      .iter()
      .enumerate()
      .filter_map(|(idx, col)| (idx != self.pk_idx).then_some(col.ty))
      .collect()
  }

  pub fn column_index(&self, name: &str) -> Option<usize> {
    self
      .columns
      .iter()
      .position(|col| col.name.eq_ignore_ascii_case(name))
  }

  pub fn encode(&self) -> Result<Vec<u8>> {
    let col_count: u16 = self
      .columns
      .len()
      .try_into()
      .map_err(|_| SchemaError::TooManyColumns {
        count: self.columns.len(),
        max: MAX_COLUMNS,
      })?;

    let mut buf = Vec::with_capacity(2 + self.columns.len() * 16);
    buf.extend_from_slice(&col_count.to_le_bytes());

    for col in &self.columns {
      let name_len: u16 = col
        .name
        .len()
        .try_into()
        .map_err(|_| SchemaError::ColumnNameTooLong {
          name: col.name.clone(),
          len: col.name.len(),
          max: MAX_NAME_LEN,
        })?;

      buf.extend_from_slice(&name_len.to_le_bytes());
      buf.extend_from_slice(col.name.as_bytes());
      buf.push(col.ty.to_tag());
      buf.push(u8::from(col.primary_key));
    }

    debug_assert!(buf.len() + ROOT_PAGE_LEN <= MAX_VALUE_LEN);

    Ok(buf)
  }

  pub fn decode(bytes: &[u8]) -> Result<Self> {
    if bytes.len() < 2 {
      return Err(SchemaError::CorruptEncoding("truncated column count"));
    }

    let col_count = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    if col_count > MAX_COLUMNS {
      return Err(SchemaError::CorruptEncoding("column count exceeds maximum"));
    }
    let mut columns = Vec::with_capacity(col_count);
    let mut pos: usize = 2;

    for _ in 0..col_count {
      let name_len_end = pos
        .checked_add(2)
        .ok_or(SchemaError::CorruptEncoding("name length offset overflow"))?;
      let name_len_bytes: [u8; 2] = bytes
        .get(pos..name_len_end)
        .ok_or(SchemaError::CorruptEncoding("truncated name length"))?
        .try_into()
        .map_err(|_| SchemaError::CorruptEncoding("invalid name length slice"))?;
      let name_len = u16::from_le_bytes(name_len_bytes) as usize;
      pos = name_len_end;

      let name_end = pos
        .checked_add(name_len)
        .ok_or(SchemaError::CorruptEncoding("name payload offset overflow"))?;
      let name_bytes = bytes
        .get(pos..name_end)
        .ok_or(SchemaError::CorruptEncoding("truncated column name"))?;
      let name = std::str::from_utf8(name_bytes)
        .map_err(|_| SchemaError::CorruptEncoding("invalid UTF-8 in column name"))?
        .to_owned();
      pos = name_end;

      let meta_end = pos
        .checked_add(2)
        .ok_or(SchemaError::CorruptEncoding("column metadata offset overflow"))?;
      let meta_bytes = bytes
        .get(pos..meta_end)
        .ok_or(SchemaError::CorruptEncoding("truncated column type/flag"))?;
      let ty = DataType::from_tag(meta_bytes[0])
        .map_err(|_| SchemaError::CorruptEncoding("unknown data type tag"))?;
      let primary_key = match meta_bytes[1] {
        0 => false,
        1 => true,
        _ => return Err(SchemaError::CorruptEncoding("invalid primary key flag")),
      };
      pos = meta_end;

      columns.push(Column {
        name,
        ty,
        primary_key,
      });
    }

    if pos != bytes.len() {
      return Err(SchemaError::CorruptEncoding("trailing bytes"));
    }

    Self::new(columns)
  }
}
