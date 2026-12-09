use std::{error::Error, fmt};

use crate::storage::paging::pager::{PagerError, PAGE_SIZE_USIZE};

pub const MAX_KEY_LEN: usize = 256;
pub const MAX_VALUE_LEN: usize = 768;

const NODE_LEAF: u8 = 1;
const NODE_INTERNAL: u8 = 2;

const LEAF_HEADER: usize = 1 + 2 + 8;
const LEAF_ENTRY_OVERHEAD: usize = 2 + 2;
const INTERNAL_HEADER: usize = 1 + 2 + 8;
const INTERNAL_ENTRY_OVERHEAD: usize = 2 + 8;

const MIN_FILL: usize = PAGE_SIZE_USIZE / 4;

#[derive(Debug)]
pub enum BTreeError {
  Pager(PagerError),
  KeyTooLarge { len: usize, max: usize },
  ValueTooLarge { len: usize, max: usize },
  CorruptNode { page_id: u64, reason: &'static str },
}

pub type Result<T> = std::result::Result<T, BTreeError>;

impl fmt::Display for BTreeError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      BTreeError::Pager(e) => write!(f, "pager error: {e}"),
      BTreeError::KeyTooLarge { len, max } => write!(f, "key of {len} bytes exceeds maximum of {max}"),
      BTreeError::ValueTooLarge { len, max } => write!(f, "value of {len} bytes exceeds maximum of {max}"),
      BTreeError::CorruptNode { page_id, reason } => write!(f, "corrupt node at page {page_id}: {reason}"),
    }
  }
}

impl Error for BTreeError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      BTreeError::Pager(e) => Some(e),
      _ => None,
    }
  }
}

impl From<PagerError> for BTreeError {
  fn from(e: PagerError) -> Self {
    Self::Pager(e)
  }
}

type Entry = (Vec<u8>, Vec<u8>);

struct Leaf {
  entries: Vec<Entry>,
  next: u64,
}

struct Internal {
  keys: Vec<Vec<u8>>,
  children: Vec<u64>,
}

enum Node {
  Leaf(Leaf),
  Internal(Internal),
}

fn leaf_entry_size(e: &Entry) -> usize {
  LEAF_ENTRY_OVERHEAD + e.0.len() + e.1.len()
}

fn internal_entry_size(key: &[u8]) -> usize {
  INTERNAL_ENTRY_OVERHEAD + key.len()
}

fn best_split(sizes: &[usize]) -> usize {
  assert!(sizes.len() >= 2);
  let total: usize = sizes.iter().sum();
  let (mut left, mut best_at, mut best_worst) = (0, 1, usize::MAX);
  
  for i in 1..sizes.len() {
    left += sizes[i - 1];
    let worst = left.max(total - left);
    if worst < best_worst {
      best_worst = worst;
      best_at = i;
    }
  }

  best_at
}

impl Leaf {
  fn size(&self) -> usize {
    LEAF_HEADER + self.entries.iter().map(leaf_entry_size).sum::<usize>()
  }

  fn find(&self, key: &[u8]) -> std::result::Result<usize, usize> {
    self.entries.binary_search_by(|(k, _)| k.as_slice().cmp(key))
  }

  fn split_off_right(&mut self) -> Leaf {
    let sizes: Vec<usize> = self.entries.iter().map(leaf_entry_size).collect();
    let at = best_split(&sizes);
    Leaf { entries: self.entries.split_off(at), next: self.next }
  }
}

fn best_promote(sizes: &[usize]) -> usize {
  assert!(sizes.len() >= 3);
  let total: usize = sizes.iter().sum();
  let (mut left, mut best_m, mut best_worst) = (0, 1, usize::MAX);

  for m in 1..sizes.len() - 1 {
    left += sizes[m - 1];
    let worst = left.max(total - left - sizes[m]);
    if worst < best_worst {
      best_worst = worst;
      best_m = m;
    }
  }
  
  best_m
}

impl Internal {
  fn size(&self) -> usize {
    INTERNAL_HEADER + self.keys.iter().map(|k| internal_entry_size(k)).sum::<usize>()
  }

  fn child_index(&self, key: &[u8]) -> usize {
    self.keys.partition_point(|k| k.as_slice() <= key)
  }

  fn split(&mut self) -> (Vec<u8>, Internal) {
    let sizes: Vec<usize> = self.keys.iter().map(|k| internal_entry_size(k)).collect();
    let m = best_promote(&sizes);
    let right_keys = self.keys.split_off(m + 1);
    let promoted = self.keys.pop().expect("promoted key");
    let right_children = self.children.split_off(m + 1);

    (promoted, Internal { keys: right_keys, children: right_children })
  }
}
