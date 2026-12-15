use std::{error::Error, fmt};

use crate::storage::btree::{MAX_KEY_LEN, MAX_VALUE_LEN};

#[derive(Debug, PartialEq, Eq)]
pub enum ValueError {
  NullPrimaryKey,
  TypeMismatch {
    expected: DataType,
    got: Option<DataType>,
  },
  ColumnCountMismatch {
    expected: usize,
    got: usize,
  },
  KeyTooLarge {
    len: usize,
    max: usize,
  },
  RowTooLarge {
    len: usize,
    max: usize,
  },
  InvalidKey(&'static str),
  CorruptEncoding(&'static str),
}

pub type Result<T> = std::result::Result<T, ValueError>;

impl fmt::Display for ValueError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      ValueError::NullPrimaryKey => write!(f, "primary key cannot be NULL"),
      ValueError::TypeMismatch { expected, got } => match got {
        Some(actual) => write!(f, "type mismatch: expected {expected}, got {actual}"),
        None => write!(f, "type mismatch: expected {expected}, got NULL"),
      },
      ValueError::ColumnCountMismatch { expected, got } => {
        write!(f, "column count mismatch: expected {expected}, got {got}")
      }
      ValueError::KeyTooLarge { len, max } => {
        write!(f, "encoded key of {len} bytes exceeds maximum of {max}")
      }
      ValueError::RowTooLarge { len, max } => {
        write!(f, "encoded row of {len} bytes exceeds maximum of {max}")
      }
      ValueError::InvalidKey(reason) => write!(f, "invalid key: {reason}"),
      ValueError::CorruptEncoding(reason) => write!(f, "corrupt row encoding: {reason}"),
    }
  }
}

impl Error for ValueError {}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum DataType {
  Int,
  Text,
  Float,
  Bool,
}

impl DataType {
  pub fn to_tag(&self) -> u8 {
    match self {
      DataType::Int => 1,
      DataType::Text => 2,
      DataType::Float => 3,
      DataType::Bool => 4,
    }
  }

  pub fn from_tag(tag: u8) -> Result<Self> {
    match tag {
      1 => Ok(DataType::Int),
      2 => Ok(DataType::Text),
      3 => Ok(DataType::Float),
      4 => Ok(DataType::Bool),
      _ => Err(ValueError::CorruptEncoding("unknown data type tag")),
    }
  }
}

impl fmt::Display for DataType {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      DataType::Int => write!(f, "INTEGER"),
      DataType::Text => write!(f, "TEXT"),
      DataType::Float => write!(f, "FLOAT"),
      DataType::Bool => write!(f, "BOOLEAN"),
    }
  }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
  Null,
  Int(i64),
  Text(String),
  Float(f64),
  Bool(bool)
}

impl Value {
  pub fn data_type(&self) -> Option<DataType> {
    match self {
      Value::Null => None,
      Value::Int(_) => Some(DataType::Int),
      Value::Text(_) => Some(DataType::Text),
      Value::Float(_) => Some(DataType::Float),
      Value::Bool(_) => Some(DataType::Bool),
    }
  }

  pub fn is_null(&self) -> bool {
    matches!(self, Value::Null)
  }

  fn float_to_sortable_u64(v: f64) -> Result<u64> {
    if v.is_nan() {
      return Err(ValueError::InvalidKey("NaN cannot be encoded as a key"));
    }
    let v = if v == 0.0 { 0.0 } else { v };
    let bits = v.to_bits();
    if (bits >> 63) != 0 {
      Ok(!bits)
    } else {
      Ok(bits ^ (1u64 << 63))
    }
  }

  fn sortable_u64_to_float(ordered: u64) -> f64 {
    let bits = if (ordered >> 63) == 0 {
      !ordered
    } else {
      ordered ^ (1u64 << 63)
    };
    f64::from_bits(bits)
  }
  
  pub fn encode_key(&self, expected: DataType) -> Result<Vec<u8>> {
    let bytes = match (self, expected) {
      (Value::Null, _) => return Err(ValueError::NullPrimaryKey),
      (Value::Int(v), DataType::Int) => {
        let ordered = (*v as u64) ^ (1u64 << 63);
        ordered.to_be_bytes().to_vec()
      }
      (Value::Text(s), DataType::Text) => s.as_bytes().to_vec(),
      (Value::Float(f), DataType::Float) => Self::float_to_sortable_u64(*f)?.to_be_bytes().to_vec(),
      (Value::Bool(b), DataType::Bool) => vec![u8::from(*b)],
      (val, exp) => {
        return Err(ValueError::TypeMismatch {
          expected: exp,
          got: val.data_type(),
        });
      }
    };

    if bytes.len() > MAX_KEY_LEN {
      return Err(ValueError::KeyTooLarge {
        len: bytes.len(),
        max: MAX_KEY_LEN
      });
    }

    Ok(bytes)
  }

  pub fn decode_key(bytes: &[u8], expected: DataType) -> Result<Self> {
    match expected {
      DataType::Int => {
        let raw: [u8; 8] = bytes
          .try_into()
          .map_err(|_| ValueError::CorruptEncoding("invalid i64 key length"))?;
        let ordered = u64::from_be_bytes(raw);
        let v = (ordered ^ (1u64 << 63)) as i64;
        
        Ok(Value::Int(v))
      }
      DataType::Text => {
        let s = std::str::from_utf8(bytes)
          .map_err(|_| ValueError::CorruptEncoding("invalid UTF-8 in text key"))?;
        
        Ok(Value::Text(s.to_owned()))
      }
      DataType::Float => {
        let raw: [u8; 8] = bytes
          .try_into()
          .map_err(|_| ValueError::CorruptEncoding("invalid f64 key length"))?;
        Ok(Value::Float(Self::sortable_u64_to_float(u64::from_be_bytes(raw))))
      }
      DataType::Bool => match bytes {
        [0] => Ok(Value::Bool(false)),
        [1] => Ok(Value::Bool(true)),
        _ => Err(ValueError::CorruptEncoding("invalid boolean key")),
      },
    }
  }
}

pub fn encode_row(values: &[Value], column_types: &[DataType]) -> Result<Vec<u8>> {
  if values.len() != column_types.len() {
    return Err(ValueError::ColumnCountMismatch {
      expected: column_types.len(),
      got: values.len(),
    });
  }
  
  let bitmap_len = values.len().div_ceil(8);
  let mut buf = vec![0u8; bitmap_len];

  for (i, (val, expected_ty)) in values.iter().zip(column_types).enumerate() {
    match val {
      Value::Null => buf[i / 8] |= 1 << (i % 8),
      Value::Int(n) if expected_ty == &DataType::Int => {
        buf.extend_from_slice(&n.to_le_bytes());
      }
      Value::Text(s) if expected_ty == &DataType::Text => {
        let len: u16 = s
          .len()
          .try_into()
          .map_err(|_| ValueError::RowTooLarge {
            len: s.len(),
            max: MAX_VALUE_LEN,
          })?;

        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
      }
      Value::Float(f) if expected_ty == &DataType::Float => {
        buf.extend_from_slice(&f.to_le_bytes());
      }
      Value::Bool(b) if expected_ty == &DataType::Bool => {
        buf.push(u8::from(*b));
      }
      other => {
        return Err(ValueError::TypeMismatch {
          expected: *expected_ty,
          got: other.data_type(),
        });
      }
    }
    
    if buf.len() > MAX_VALUE_LEN {
      
      return Err(ValueError::RowTooLarge {
        len: buf.len(),
        max: MAX_VALUE_LEN,
      });
    }
  }

  Ok(buf)
}

pub fn decode_row(bytes: &[u8], column_types: &[DataType]) -> Result<Vec<Value>> {
  let bitmap_len = column_types.len().div_ceil(8);
  if bytes.len() < bitmap_len {
    return Err(ValueError::CorruptEncoding("truncated null bitmap"));
  }

  let bitmap = &bytes[..bitmap_len];
  let mut pos = bitmap_len;
  let mut values = Vec::with_capacity(column_types.len());

  for (i, ty) in column_types.iter().enumerate() {
    let is_null = (bitmap[i / 8] & (1 << (i % 8))) != 0;
    if is_null {
      values.push(Value::Null);
      continue;
    }

    match ty {
      DataType::Int => {
        let end = pos
          .checked_add(8)
          .ok_or(ValueError::CorruptEncoding("integer offset overflow"))?;
        if end > bytes.len() {
          return Err(ValueError::CorruptEncoding("truncated integer column"));
        }
        
        let n = i64::from_le_bytes(bytes[pos..end].try_into().unwrap());
        pos = end;
        values.push(Value::Int(n));
      }
      DataType::Text => {
        let len_end = pos
          .checked_add(2)
          .ok_or(ValueError::CorruptEncoding("text length offset overflow"))?;
        if len_end > bytes.len() {
          return Err(ValueError::CorruptEncoding("truncated text length prefix"));
        }
        let len = u16::from_le_bytes(bytes[pos..len_end].try_into().unwrap()) as usize;
        pos = len_end;

        let str_end = pos
          .checked_add(len)
          .ok_or(ValueError::CorruptEncoding("text payload offset overflow"))?;
        if str_end > bytes.len() {
          return Err(ValueError::CorruptEncoding("truncated text payload"));
        }
        
        let s = std::str::from_utf8(&bytes[pos..str_end])
          .map_err(|_| ValueError::CorruptEncoding("invalid UTF-8 in text column"))?;
        pos = str_end;
        values.push(Value::Text(s.to_owned()));
      }
      DataType::Float => {
        let end = pos
          .checked_add(8)
          .ok_or(ValueError::CorruptEncoding("float offset overflow"))?;
        if end > bytes.len() {
          return Err(ValueError::CorruptEncoding("truncated float column"));
        }

        let f = f64::from_le_bytes(bytes[pos..end].try_into().unwrap());
        pos = end;
        values.push(Value::Float(f));
      }
      DataType::Bool => {
        if pos >= bytes.len() {
          return Err(ValueError::CorruptEncoding("truncated boolean column"));
        }
        
        let val = match bytes[pos] {
          0 => Value::Bool(false),
          1 => Value::Bool(true),
          _ => return Err(ValueError::CorruptEncoding("invalid boolean byte")),
        };
        pos = pos.checked_add(1).ok_or(ValueError::CorruptEncoding("boolean offset overflow"))?;
        values.push(val);
      }
    }
  }

  if pos != bytes.len() {
    return Err(ValueError::CorruptEncoding("trailing bytes"));
  }

  Ok(values)
}

#[cfg(test)]
mod tests {
  use super::*;

  const ALL_TYPES: [DataType; 4] = [DataType::Int, DataType::Text, DataType::Float, DataType::Bool];

  fn roundtrip_key(v: Value, ty: DataType) -> Value {
    let bytes = v.encode_key(ty).unwrap();
    Value::decode_key(&bytes, ty).unwrap()
  }

  fn roundtrip_row(values: Vec<Value>, types: &[DataType]) -> Vec<Value> {
    let bytes = encode_row(&values, types).unwrap();
    decode_row(&bytes, types).unwrap()
  }

  fn assert_corrupt<T: std::fmt::Debug>(r: Result<T>, reason: &str) {
    match r {
      Err(ValueError::CorruptEncoding(got)) => assert_eq!(got, reason),
      other => panic!("expected CorruptEncoding({reason:?}), got {other:?}"),
    }
  }

  #[test]
  fn data_type_tag_roundtrip() {
    for ty in ALL_TYPES {
      assert_eq!(DataType::from_tag(ty.to_tag()).unwrap(), ty);
    }
  }

  #[test]
  fn data_type_tags_are_distinct() {
    let mut tags: Vec<u8> = ALL_TYPES.iter().map(|t| t.to_tag()).collect();
    tags.sort();
    tags.dedup();
    assert_eq!(tags.len(), ALL_TYPES.len());
  }

  #[test]
  fn data_type_rejects_unknown_tags() {
    assert_corrupt(DataType::from_tag(0), "unknown data type tag");
    assert_corrupt(DataType::from_tag(5), "unknown data type tag");
    assert_corrupt(DataType::from_tag(255), "unknown data type tag");
  }

  #[test]
  fn data_type_display() {
    assert_eq!(DataType::Int.to_string(), "INTEGER");
    assert_eq!(DataType::Text.to_string(), "TEXT");
    assert_eq!(DataType::Float.to_string(), "FLOAT");
    assert_eq!(DataType::Bool.to_string(), "BOOLEAN");
  }

  #[test]
  fn error_display_messages() {
    assert_eq!(
      ValueError::NullPrimaryKey.to_string(),
      "primary key cannot be NULL"
    );
    assert_eq!(
      ValueError::TypeMismatch { expected: DataType::Int, got: Some(DataType::Text) }.to_string(),
      "type mismatch: expected INTEGER, got TEXT"
    );
    assert_eq!(
      ValueError::TypeMismatch { expected: DataType::Int, got: None }.to_string(),
      "type mismatch: expected INTEGER, got NULL"
    );
    assert_eq!(
      ValueError::ColumnCountMismatch { expected: 2, got: 3 }.to_string(),
      "column count mismatch: expected 2, got 3"
    );
    assert_eq!(
      ValueError::KeyTooLarge { len: 10, max: 5 }.to_string(),
      "encoded key of 10 bytes exceeds maximum of 5"
    );
    assert_eq!(
      ValueError::RowTooLarge { len: 10, max: 5 }.to_string(),
      "encoded row of 10 bytes exceeds maximum of 5"
    );
    assert_eq!(
      ValueError::InvalidKey("x").to_string(),
      "invalid key: x"
    );
    assert_eq!(
      ValueError::CorruptEncoding("y").to_string(),
      "corrupt row encoding: y"
    );
  }

  #[test]
  fn value_data_type_and_is_null() {
    assert_eq!(Value::Null.data_type(), None);
    assert_eq!(Value::Int(1).data_type(), Some(DataType::Int));
    assert_eq!(Value::Text("a".into()).data_type(), Some(DataType::Text));
    assert_eq!(Value::Float(1.0).data_type(), Some(DataType::Float));
    assert_eq!(Value::Bool(true).data_type(), Some(DataType::Bool));

    assert!(Value::Null.is_null());
    assert!(!Value::Int(0).is_null());
    assert!(!Value::Text(String::new()).is_null());
  }

  #[test]
  fn int_key_roundtrip() {
    for v in [i64::MIN, -1_000_000, -1, 0, 1, 42, i64::MAX] {
      assert_eq!(roundtrip_key(Value::Int(v), DataType::Int), Value::Int(v));
    }
  }

  #[test]
  fn text_key_roundtrip() {
    for s in ["", "a", "hello world", "héllo", "日本語", "emoji 🦀"] {
      assert_eq!(
        roundtrip_key(Value::Text(s.into()), DataType::Text),
        Value::Text(s.into())
      );
    }
  }

  #[test]
  fn float_key_roundtrip() {
    for f in [
      f64::NEG_INFINITY,
      f64::MIN,
      -1.5,
      -f64::MIN_POSITIVE,
      0.0,
      f64::MIN_POSITIVE,
      1.5,
      f64::MAX,
      f64::INFINITY,
    ] {
      assert_eq!(roundtrip_key(Value::Float(f), DataType::Float), Value::Float(f));
    }
  }

  #[test]
  fn bool_key_roundtrip() {
    assert_eq!(roundtrip_key(Value::Bool(false), DataType::Bool), Value::Bool(false));
    assert_eq!(roundtrip_key(Value::Bool(true), DataType::Bool), Value::Bool(true));
  }

  #[test]
  fn int_keys_sort_like_integers() {
    let vals = [i64::MIN, -100, -1, 0, 1, 100, i64::MAX];
    let keys: Vec<Vec<u8>> = vals
      .iter()
      .map(|v| Value::Int(*v).encode_key(DataType::Int).unwrap())
      .collect();
    for w in keys.windows(2) {
      assert!(w[0] < w[1], "{:?} !< {:?}", w[0], w[1]);
    }
  }

  #[test]
  fn float_keys_sort_like_floats() {
    let vals = [
      f64::NEG_INFINITY,
      -1e300,
      -2.5,
      -1.0,
      -f64::MIN_POSITIVE,
      0.0,
      f64::MIN_POSITIVE,
      1.0,
      2.5,
      1e300,
      f64::INFINITY,
    ];
    let keys: Vec<Vec<u8>> = vals
      .iter()
      .map(|v| Value::Float(*v).encode_key(DataType::Float).unwrap())
      .collect();
    for w in keys.windows(2) {
      assert!(w[0] < w[1], "{:?} !< {:?}", w[0], w[1]);
    }
  }

  #[test]
  fn bool_keys_sort_false_before_true() {
    let f = Value::Bool(false).encode_key(DataType::Bool).unwrap();
    let t = Value::Bool(true).encode_key(DataType::Bool).unwrap();
    assert!(f < t);
  }

  #[test]
  fn negative_zero_and_positive_zero_share_a_key() {
    let a = Value::Float(0.0).encode_key(DataType::Float).unwrap();
    let b = Value::Float(-0.0).encode_key(DataType::Float).unwrap();
    assert_eq!(a, b);
    match Value::decode_key(&b, DataType::Float).unwrap() {
      Value::Float(f) => assert!(f == 0.0 && f.is_sign_positive()),
      other => panic!("unexpected {other:?}"),
    }
  }

  #[test]
  fn float_sortable_helpers_are_inverse() {
    for f in [-3.25, -0.5, 0.0, 0.5, 3.25, f64::INFINITY, f64::NEG_INFINITY] {
      let u = Value::float_to_sortable_u64(f).unwrap();
      assert_eq!(Value::sortable_u64_to_float(u), f);
    }
  }

  #[test]
  fn null_key_is_rejected_for_every_type() {
    for ty in ALL_TYPES {
      assert_eq!(Value::Null.encode_key(ty), Err(ValueError::NullPrimaryKey));
    }
  }

  #[test]
  fn nan_key_is_rejected() {
    assert_eq!(
      Value::Float(f64::NAN).encode_key(DataType::Float),
      Err(ValueError::InvalidKey("NaN cannot be encoded as a key"))
    );
  }

  #[test]
  fn key_type_mismatch_is_rejected() {
    assert_eq!(
      Value::Int(1).encode_key(DataType::Text),
      Err(ValueError::TypeMismatch {
        expected: DataType::Text,
        got: Some(DataType::Int)
      })
    );
    assert_eq!(
      Value::Text("x".into()).encode_key(DataType::Bool),
      Err(ValueError::TypeMismatch {
        expected: DataType::Bool,
        got: Some(DataType::Text)
      })
    );
    assert_eq!(
      Value::Float(1.0).encode_key(DataType::Int),
      Err(ValueError::TypeMismatch {
        expected: DataType::Int,
        got: Some(DataType::Float)
      })
    );
  }

  #[test]
  fn text_key_at_max_len_ok_and_over_max_len_rejected() {
    let ok = Value::Text("a".repeat(MAX_KEY_LEN));
    assert_eq!(ok.encode_key(DataType::Text).unwrap().len(), MAX_KEY_LEN);

    let too_big = Value::Text("a".repeat(MAX_KEY_LEN + 1));
    assert_eq!(
      too_big.encode_key(DataType::Text),
      Err(ValueError::KeyTooLarge {
        len: MAX_KEY_LEN + 1,
        max: MAX_KEY_LEN
      })
    );
  }

  #[test]
  fn decode_int_key_wrong_length() {
    assert_corrupt(Value::decode_key(&[], DataType::Int), "invalid i64 key length");
    assert_corrupt(Value::decode_key(&[0; 7], DataType::Int), "invalid i64 key length");
    assert_corrupt(Value::decode_key(&[0; 9], DataType::Int), "invalid i64 key length");
  }

  #[test]
  fn decode_float_key_wrong_length() {
    assert_corrupt(Value::decode_key(&[0; 4], DataType::Float), "invalid f64 key length");
    assert_corrupt(Value::decode_key(&[0; 9], DataType::Float), "invalid f64 key length");
  }

  #[test]
  fn decode_text_key_invalid_utf8() {
    assert_corrupt(
      Value::decode_key(&[0xFF, 0xFE], DataType::Text),
      "invalid UTF-8 in text key",
    );
  }

  #[test]
  fn decode_bool_key_invalid() {
    assert_corrupt(Value::decode_key(&[], DataType::Bool), "invalid boolean key");
    assert_corrupt(Value::decode_key(&[2], DataType::Bool), "invalid boolean key");
    assert_corrupt(Value::decode_key(&[0, 0], DataType::Bool), "invalid boolean key");
  }

  #[test]
  fn row_roundtrip_all_types() {
    let types = [DataType::Int, DataType::Text, DataType::Float, DataType::Bool];
    let row = vec![
      Value::Int(-42),
      Value::Text("héllo 🦀".into()),
      Value::Float(3.14159),
      Value::Bool(true),
    ];
    assert_eq!(roundtrip_row(row.clone(), &types), row);
  }

  #[test]
  fn row_roundtrip_with_nulls() {
    let types = [DataType::Int, DataType::Text, DataType::Float, DataType::Bool];
    let row = vec![Value::Null, Value::Text("x".into()), Value::Null, Value::Bool(false)];
    assert_eq!(roundtrip_row(row.clone(), &types), row);

    let all_null = vec![Value::Null; 4];
    assert_eq!(roundtrip_row(all_null.clone(), &types), all_null);
  }

  #[test]
  fn row_roundtrip_empty_row() {
    assert_eq!(roundtrip_row(vec![], &[]), vec![]);
    assert_eq!(encode_row(&[], &[]).unwrap(), Vec::<u8>::new());
  }

  #[test]
  fn row_roundtrip_empty_text() {
    let types = [DataType::Text];
    let row = vec![Value::Text(String::new())];
    assert_eq!(roundtrip_row(row.clone(), &types), row);
  }

  #[test]
  fn row_roundtrip_preserves_special_floats() {
    let types = [DataType::Float; 4];
    let row = vec![
      Value::Float(f64::INFINITY),
      Value::Float(f64::NEG_INFINITY),
      Value::Float(-0.0),
      Value::Float(f64::MIN_POSITIVE),
    ];
    let out = roundtrip_row(row.clone(), &types);
    assert_eq!(out, row);
    match &out[2] {
      Value::Float(f) => assert!(f.is_sign_negative()),
      _ => unreachable!(),
    }
  }

  #[test]
  fn row_roundtrip_nan_is_allowed_in_rows() {
    let types = [DataType::Float];
    let bytes = encode_row(&[Value::Float(f64::NAN)], &types).unwrap();
    match &decode_row(&bytes, &types).unwrap()[0] {
      Value::Float(f) => assert!(f.is_nan()),
      other => panic!("unexpected {other:?}"),
    }
  }

  #[test]
  fn row_roundtrip_more_than_eight_columns() {
    let types = vec![DataType::Int; 10];
    let mut row: Vec<Value> = (0..10).map(Value::Int).collect();
    row[0] = Value::Null;
    row[7] = Value::Null;
    row[8] = Value::Null;
    row[9] = Value::Null;
    assert_eq!(roundtrip_row(row.clone(), &types), row);
  }

  #[test]
  fn row_layout_is_bitmap_then_little_endian_fields() {
    let types = [DataType::Int, DataType::Text, DataType::Bool];
    let row = [Value::Int(1), Value::Text("ab".into()), Value::Bool(true)];
    let bytes = encode_row(&row, &types).unwrap();

    let mut expected = vec![0u8];
    expected.extend_from_slice(&1i64.to_le_bytes());
    expected.extend_from_slice(&2u16.to_le_bytes());
    expected.extend_from_slice(b"ab");
    expected.push(1);
    assert_eq!(bytes, expected);
  }

  #[test]
  fn row_null_bitmap_bits_and_no_payload_for_nulls() {
    let types = [DataType::Int, DataType::Int, DataType::Int];
    let row = [Value::Null, Value::Int(5), Value::Null];
    let bytes = encode_row(&row, &types).unwrap();

    assert_eq!(bytes[0], 0b0000_0101);
    assert_eq!(bytes.len(), 1 + 8);
  }

  #[test]
  fn encode_row_column_count_mismatch() {
    assert_eq!(
      encode_row(&[Value::Int(1)], &[DataType::Int, DataType::Int]),
      Err(ValueError::ColumnCountMismatch { expected: 2, got: 1 })
    );
    assert_eq!(
      encode_row(&[Value::Int(1), Value::Int(2)], &[DataType::Int]),
      Err(ValueError::ColumnCountMismatch { expected: 1, got: 2 })
    );
  }

  #[test]
  fn encode_row_type_mismatch() {
    assert_eq!(
      encode_row(&[Value::Text("x".into())], &[DataType::Int]),
      Err(ValueError::TypeMismatch {
        expected: DataType::Int,
        got: Some(DataType::Text)
      })
    );
    assert_eq!(
      encode_row(&[Value::Bool(true)], &[DataType::Float]),
      Err(ValueError::TypeMismatch {
        expected: DataType::Float,
        got: Some(DataType::Bool)
      })
    );
  }

  #[test]
  fn encode_row_null_is_accepted_for_any_column_type() {
    for ty in ALL_TYPES {
      assert!(encode_row(&[Value::Null], &[ty]).is_ok());
    }
  }

  #[test]
  fn encode_row_rejects_oversized_text() {
    let big = "x".repeat(MAX_VALUE_LEN.max(u16::MAX as usize) + 1);
    assert!(matches!(
      encode_row(&[Value::Text(big)], &[DataType::Text]),
      Err(ValueError::RowTooLarge { .. })
    ));
  }

  #[test]
  fn encode_row_rejects_row_that_grows_past_max_value_len() {
    let cols = MAX_VALUE_LEN / 8 + 2;
    let types = vec![DataType::Int; cols];
    let row = vec![Value::Int(1); cols];
    assert!(matches!(
      encode_row(&row, &types),
      Err(ValueError::RowTooLarge { max, .. }) if max == MAX_VALUE_LEN
    ));
  }

  #[test]
  fn encode_row_text_exactly_at_limit_is_ok_and_one_more_is_not() {
    let overhead = 3;
    if MAX_VALUE_LEN > overhead && MAX_VALUE_LEN - overhead <= u16::MAX as usize {
      let n = MAX_VALUE_LEN - overhead;
      let ok = encode_row(&[Value::Text("a".repeat(n))], &[DataType::Text]).unwrap();
      assert_eq!(ok.len(), MAX_VALUE_LEN);

      assert!(matches!(
        encode_row(&[Value::Text("a".repeat(n + 1))], &[DataType::Text]),
        Err(ValueError::RowTooLarge { .. })
      ));
    }
  }

  #[test]
  fn decode_row_truncated_bitmap() {
    assert_corrupt(decode_row(&[], &[DataType::Int]), "truncated null bitmap");
    assert_corrupt(decode_row(&[0], &[DataType::Int; 9]), "truncated null bitmap");
  }

  #[test]
  fn decode_row_truncated_int() {
    let mut b = vec![0u8];
    b.extend_from_slice(&[1, 2, 3]);
    assert_corrupt(decode_row(&b, &[DataType::Int]), "truncated integer column");
  }

  #[test]
  fn decode_row_truncated_float() {
    let mut b = vec![0u8];
    b.extend_from_slice(&[1, 2, 3, 4, 5]);
    assert_corrupt(decode_row(&b, &[DataType::Float]), "truncated float column");
  }

  #[test]
  fn decode_row_truncated_text_length_prefix() {
    assert_corrupt(
      decode_row(&[0, 5], &[DataType::Text]),
      "truncated text length prefix",
    );
  }

  #[test]
  fn decode_row_truncated_text_payload() {
    let mut b = vec![0u8];
    b.extend_from_slice(&10u16.to_le_bytes());
    b.extend_from_slice(b"abc");
    assert_corrupt(decode_row(&b, &[DataType::Text]), "truncated text payload");
  }

  #[test]
  fn decode_row_invalid_utf8_text() {
    let mut b = vec![0u8];
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&[0xFF, 0xFE]);
    assert_corrupt(decode_row(&b, &[DataType::Text]), "invalid UTF-8 in text column");
  }

  #[test]
  fn decode_row_truncated_bool() {
    assert_corrupt(decode_row(&[0], &[DataType::Bool]), "truncated boolean column");
  }

  #[test]
  fn decode_row_invalid_bool_byte() {
    assert_corrupt(decode_row(&[0, 2], &[DataType::Bool]), "invalid boolean byte");
  }

  #[test]
  fn decode_row_trailing_bytes() {
    let mut b = encode_row(&[Value::Int(1)], &[DataType::Int]).unwrap();
    b.push(0);
    assert_corrupt(decode_row(&b, &[DataType::Int]), "trailing bytes");
  }

  #[test]
  fn decode_row_null_bit_with_leftover_payload_is_trailing_bytes() {
    let mut b = vec![1u8];
    b.extend_from_slice(&7i64.to_le_bytes());
    assert_corrupt(decode_row(&b, &[DataType::Int]), "trailing bytes");
  }

  #[test]
  fn decode_row_empty_schema_requires_empty_bytes() {
    assert_eq!(decode_row(&[], &[]).unwrap(), vec![]);
    assert_corrupt(decode_row(&[0], &[]), "trailing bytes");
  }

  #[test]
  fn decode_row_uses_schema_not_data_to_interpret_bytes() {
    let bytes = encode_row(&[Value::Int(1)], &[DataType::Int]).unwrap();
    assert!(decode_row(&bytes, &[DataType::Bool]).is_err());
  }
}
