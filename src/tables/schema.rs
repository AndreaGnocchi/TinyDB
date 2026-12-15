use std::{collections::HashSet, error::Error, fmt};

use crate::{storage::btree::MAX_VALUE_LEN, tables::value::DataType};

const MAX_COLUMNS: usize = 128;
pub const MAX_NAME_LEN: usize = 64;
pub const ROOT_PAGE_LEN: usize = 8;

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

impl Error for SchemaError {}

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

#[cfg(test)]
mod tests {
  use super::*;

  fn col(name: &str, ty: DataType, pk: bool) -> Column {
    Column::new(name.to_string(), ty, pk)
  }

  fn pk(name: &str) -> Column {
    col(name, DataType::Int, true)
  }

  fn text(name: &str) -> Column {
    col(name, DataType::Text, false)
  }

  fn err(columns: Vec<Column>) -> SchemaError {
    Schema::new(columns).unwrap_err()
  }

  fn all_types() -> Vec<DataType> {
    (0..=255u8).filter_map(|t| DataType::from_tag(t).ok()).collect()
  }

  fn raw(count: u16, cols: &[(&[u8], u8, u8)]) -> Vec<u8> {
    let mut out = count.to_le_bytes().to_vec();
    for (name, tag, flag) in cols {
      out.extend((name.len() as u16).to_le_bytes());
      out.extend(*name);
      out.extend([*tag, *flag]);
    }
    out
  }

  fn corrupt(bytes: &[u8]) -> &'static str {
    match Schema::decode(bytes) {
      Err(SchemaError::CorruptEncoding(reason)) => reason,
      other => panic!("expected CorruptEncoding, got {other:?}"),
    }
  }

  fn schema_with_encoded_len(total: usize) -> Result<Schema> {
    let mut remaining = total - 2;
    let mut columns = vec![];
    while remaining > 0 {
      let cost = match remaining {
        r if r <= 68 => r,
        r if r - 68 >= 5 => 68,
        r => r - 5,
      };
      let first = (b'a' + columns.len() as u8) as char;
      let name = format!("{first}{}", "x".repeat(cost - 5));
      columns.push(if columns.is_empty() { col(&name, DataType::Int, true) } else { text(&name) });
      remaining -= cost;
    }
    Schema::new(columns)
  }

  #[test]
  fn accessors_describe_the_schema() {
    let s = Schema::new(vec![text("Name"), pk("id"), col("score", all_types()[0], false)]).unwrap();

    assert_eq!(s.columns().len(), 3);
    assert_eq!(s.pk_index(), 1);
    assert_eq!(s.pk_column().name, "id");
    assert_eq!(s.pk_type(), DataType::Int);
    assert_eq!(s.value_types(), vec![DataType::Text, all_types()[0]]);
  }

  #[test]
  fn column_index_ignores_ascii_case() {
    let s = Schema::new(vec![pk("Id"), text("Name")]).unwrap();
    assert_eq!(s.column_index("id"), Some(0));
    assert_eq!(s.column_index("NAME"), Some(1));
    assert_eq!(s.column_index("missing"), None);
    assert_eq!(s.column_index(""), None);
  }

  #[test]
  fn primary_key_can_be_text_and_can_sit_anywhere() {
    for at in 0..3 {
      let mut cols = vec![text("a"), text("b")];
      cols.insert(at, col("k", DataType::Text, true));
      let s = Schema::new(cols).unwrap();
      assert_eq!((s.pk_index(), s.pk_type()), (at, DataType::Text));
      assert_eq!(s.value_types(), vec![DataType::Text, DataType::Text]);
    }
  }

  #[test]
  fn single_column_schema_has_no_value_types() {
    let s = Schema::new(vec![pk("id")]).unwrap();
    assert!(s.value_types().is_empty());
  }

  #[test]
  fn rejects_empty_column_list() {
    assert_eq!(err(vec![]), SchemaError::EmptyColumns);
  }

  #[test]
  fn rejects_missing_and_multiple_primary_keys() {
    assert_eq!(err(vec![text("a"), text("b")]), SchemaError::MissingPrimaryKey);
    assert_eq!(err(vec![pk("a"), pk("b")]), SchemaError::MultiplePrimaryKeys);
  }

  #[test]
  fn rejects_primary_key_types_other_than_int_and_text() {
    let others: Vec<_> = all_types().into_iter().filter(|t| !matches!(t, DataType::Int | DataType::Text)).collect();
    for ty in others {
      assert_eq!(err(vec![col("k", ty, true)]), SchemaError::InvalidPrimaryKeyType { ty });
      Schema::new(vec![pk("id"), col("v", ty, false)]).unwrap();
    }
  }

  #[test]
  fn second_primary_key_is_reported_before_its_type() {
    let bad = all_types().into_iter().find(|t| !matches!(t, DataType::Int | DataType::Text));
    if let Some(ty) = bad {
      assert_eq!(err(vec![pk("a"), col("b", ty, true)]), SchemaError::MultiplePrimaryKeys);
    }
  }

  #[test]
  fn duplicate_names_are_detected_ignoring_ascii_case() {
    assert_eq!(err(vec![pk("id"), text("id")]), SchemaError::DuplicateColumn { name: "id".into() });
    assert_eq!(err(vec![pk("Id"), text("iD")]), SchemaError::DuplicateColumn { name: "iD".into() });
  }

  #[test]
  fn name_length_limit_counts_bytes() {
    Schema::new(vec![pk(&"a".repeat(64))]).unwrap();
    Schema::new(vec![pk(&"é".repeat(32))]).unwrap(); // 64 bytes

    let long = "a".repeat(65);
    assert_eq!(err(vec![pk(&long)]), SchemaError::ColumnNameTooLong { name: long, len: 65, max: 64 });
    let wide = "é".repeat(33); // 33 chars, 66 bytes
    assert_eq!(err(vec![pk(&wide)]), SchemaError::ColumnNameTooLong { name: wide, len: 66, max: 64 });
  }

  #[test]
  fn rejects_empty_column_name() {
    assert_eq!(err(vec![pk("id"), text("")]), SchemaError::EmptyColumnName);
  }

  fn many_columns(n: usize) -> Vec<Column> {
    (0..n)
      .map(|i| {
        let name = if i < 26 {
          ((b'a' + i as u8) as char).to_string()
        } else {
          format!("{}{}", (b'a' + (i / 26) as u8) as char, (b'a' + (i % 26) as u8) as char)
        };
        if i == 0 { col(&name, DataType::Int, true) } else { text(&name) }
      })
      .collect()
  }

  #[test]
  fn column_count_limit() {
    assert_eq!(Schema::new(many_columns(128)).unwrap().columns().len(), 128);
    assert_eq!(err(many_columns(129)), SchemaError::TooManyColumns { count: 129, max: 128 });
  }

  #[test]
  fn encoded_size_limit_is_exact() {
    let max = MAX_VALUE_LEN - ROOT_PAGE_LEN;
    let ok = schema_with_encoded_len(max).unwrap();
    assert_eq!(ok.encode().unwrap().len(), max);

    assert_eq!(
      schema_with_encoded_len(max + 1).unwrap_err(),
      SchemaError::SchemaTooLarge { len: MAX_VALUE_LEN + 1, max: MAX_VALUE_LEN }
    );
  }

  #[test]
  fn encode_has_the_documented_layout() {
    let s = Schema::new(vec![pk("id"), text("name")]).unwrap();
    let want = raw(2, &[(b"id", DataType::Int.to_tag(), 1), (b"name", DataType::Text.to_tag(), 0)]);
    assert_eq!(s.encode().unwrap(), want);
  }

  #[test]
  fn encoded_len_matches_encode() {
    for n in 1..=30 {
      let s = Schema::new(many_columns(n)).unwrap();
      assert_eq!(Schema::encoded_len(s.columns()), s.encode().unwrap().len());
    }
  }

  #[test]
  fn round_trips_every_type_and_pk_position() {
    for ty in all_types() {
      let mut cols = vec![col("v", ty, false), text("t")];
      for at in 0..3 {
        cols.insert(at, pk("id"));
        let s = Schema::new(cols.clone()).unwrap();
        assert_eq!(Schema::decode(&s.encode().unwrap()).unwrap(), s, "{ty:?} pk at {at}");
        cols.remove(at);
      }
    }
  }

  #[test]
  fn round_trips_unicode_names_and_the_largest_schema() {
    let s = Schema::new(vec![pk("clé"), text("日本語"), text("ñ")]).unwrap();
    assert_eq!(Schema::decode(&s.encode().unwrap()).unwrap(), s);

    let big = schema_with_encoded_len(MAX_VALUE_LEN - ROOT_PAGE_LEN).unwrap();
    assert_eq!(Schema::decode(&big.encode().unwrap()).unwrap(), big);

    let many = Schema::new(many_columns(128)).unwrap();
    assert_eq!(Schema::decode(&many.encode().unwrap()).unwrap(), many);
  }

  #[test]
  fn decode_rejects_truncated_count() {
    assert_eq!(corrupt(&[]), "truncated column count");
    assert_eq!(corrupt(&[1]), "truncated column count");
  }

  #[test]
  fn decode_rejects_oversized_count() {
    assert_eq!(corrupt(&129u16.to_le_bytes()), "column count exceeds maximum");
    assert_eq!(corrupt(&u16::MAX.to_le_bytes()), "column count exceeds maximum");
  }

  #[test]
  fn every_proper_prefix_of_a_valid_encoding_is_rejected() {
    let s = Schema::new(vec![pk("id"), text("name"), text("é")]).unwrap();
    let bytes = s.encode().unwrap();
    for len in 0..bytes.len() {
      assert!(matches!(Schema::decode(&bytes[..len]), Err(SchemaError::CorruptEncoding(_))), "prefix {len}");
    }
  }

  #[test]
  fn decode_reports_each_field_failure() {
    let int = DataType::Int.to_tag();
    let bad_tag = (0..=255u8).find(|t| DataType::from_tag(*t).is_err()).unwrap();

    assert_eq!(corrupt(&raw(1, &[(b"id", int, 1)]).into_iter().chain([0]).collect::<Vec<_>>()), "trailing bytes");
    assert_eq!(corrupt(&raw(1, &[(&[0xFF, 0xFE], int, 1)])), "invalid UTF-8 in column name");
    assert_eq!(corrupt(&raw(1, &[(b"id", bad_tag, 1)])), "unknown data type tag");
    assert_eq!(corrupt(&raw(1, &[(b"id", int, 2)])), "invalid primary key flag");
    assert_eq!(corrupt(&[1, 0, 0xFF, 0xFF]), "truncated column name");
    assert_eq!(corrupt(&[1, 0, 0]), "truncated name length");
    assert_eq!(corrupt(&[1, 0, 1, 0, b'a', int]), "truncated column type/flag");
  }

  #[test]
  fn decode_applies_schema_validation() {
    let (int, txt) = (DataType::Int.to_tag(), DataType::Text.to_tag());
    let decode = |count, cols: &[(&[u8], u8, u8)]| Schema::decode(&raw(count, cols)).unwrap_err();

    assert_eq!(decode(0, &[]), SchemaError::EmptyColumns);
    assert_eq!(decode(1, &[(b"a", txt, 0)]), SchemaError::MissingPrimaryKey);
    assert_eq!(decode(2, &[(b"a", int, 1), (b"b", int, 1)]), SchemaError::MultiplePrimaryKeys);
    assert_eq!(decode(2, &[(b"a", int, 1), (b"A", txt, 0)]), SchemaError::DuplicateColumn { name: "A".into() });
    assert_eq!(decode(2, &[(b"a", int, 1), (b"", txt, 0)]), SchemaError::EmptyColumnName);
    assert!(matches!(decode(1, &[(&[b'a'; 65], int, 1)]), SchemaError::ColumnNameTooLong { len: 65, .. }));

    let names: Vec<Vec<u8>> = (0..12u8).map(|i| [vec![b'a' + i], vec![b'x'; 63]].concat()).collect();
    let cols: Vec<(&[u8], u8, u8)> =
      names.iter().enumerate().map(|(i, n)| (n.as_slice(), int, u8::from(i == 0))).collect();
    assert!(matches!(decode(12, &cols), SchemaError::SchemaTooLarge { len: 826, max: 768 }));
  }

  #[test]
  fn decode_never_panics_and_accepted_input_is_stable() {
    let seeds = [
      Schema::new(vec![pk("id"), text("name")]).unwrap().encode().unwrap(),
      Schema::new(vec![text("a"), col("k", DataType::Text, true)]).unwrap().encode().unwrap(),
    ];

    let check = |bytes: &[u8]| {
      if let Ok(s) = Schema::decode(bytes) {
        assert_eq!(Schema::decode(&s.encode().unwrap()).unwrap(), s);
      }
    };

    for seed in &seeds {
      for i in 0..seed.len() {
        for v in 0..=255u8 {
          let mut b = seed.clone();
          b[i] = v;
          check(&b);
        }
      }
    }

    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..20_000 {
      let len = {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        (x % 40) as usize
      };
      let bytes: Vec<u8> = (0..len)
        .map(|_| {
          x ^= x << 13; x ^= x >> 7; x ^= x << 17;
          x as u8
        })
        .collect();
      check(&bytes);
    }
  }

  #[test]
  fn error_messages_are_readable() {
    assert_eq!(SchemaError::EmptyColumns.to_string(), "schema must contain at least one column");
    assert_eq!(
      SchemaError::TooManyColumns { count: 129, max: 128 }.to_string(),
      "column count 129 exceeds maximum of 128"
    );
    assert_eq!(
      SchemaError::CorruptEncoding("trailing bytes").to_string(),
      "corrupt schema encoding: trailing bytes"
    );
    assert!(SchemaError::DuplicateColumn { name: "id".into() }.to_string().contains("id"));
  }
}
