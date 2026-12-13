use std::fmt;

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
