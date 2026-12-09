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

#[allow(dead_code)]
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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

#[allow(dead_code)]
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

struct Reader<'a> {
  buf: &'a [u8],
  pos: usize,
  page_id: u64,
}

#[allow(dead_code)]
impl<'a> Reader<'a> {
  fn corrupt(&self, reason: &'static str) -> BTreeError {
    BTreeError::CorruptNode { page_id: self.page_id, reason }
  }

  fn take(&mut self, n: usize) -> Result<&'a [u8]> {
    let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len());
    let Some(end) = end else {
      return Err(self.corrupt("entry runs past end of page"));
    };

    let out = &self.buf[self.pos..end];
    self.pos = end;
    
    Ok(out)
  }

  fn u16(&mut self) -> Result<u16> {
    Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
  }

  fn u64(&mut self) -> Result<u64> {
    Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
  }
}

#[allow(dead_code)]
fn decode_node(page_id: u64, buf: &[u8; PAGE_SIZE_USIZE]) -> Result<Node> {
  let mut r = Reader { buf, pos: 0, page_id };
  let kind = r.take(1)?[0];
  let count = r.u16()? as usize;

  match kind {
    NODE_LEAF => {
      let next = r.u64()?;
      let remaining_entries = buf.len().saturating_sub(r.pos) / LEAF_ENTRY_OVERHEAD;
      let cap = count.min(remaining_entries);
      let mut entries: Vec<Entry> = Vec::with_capacity(cap);

      for _ in 0..count {
        let klen = r.u16()? as usize;
        if klen > MAX_KEY_LEN {
          return Err(r.corrupt("key exceeds MAX_KEY_LEN"));
        }

        let vlen = r.u16()? as usize;
        if vlen > MAX_VALUE_LEN {
          return Err(r.corrupt("value exceeds MAX_VALUE_LEN"));
        }

        let key = r.take(klen)?.to_vec();
        if let Some((prev_key, _)) = entries.last() && prev_key.as_slice() >= key.as_slice() {
          return Err(r.corrupt("leaf keys not in strictly ascending order"));
        }

        let value = r.take(vlen)?.to_vec();
        entries.push((key, value));
      }

      Ok(Node::Leaf(Leaf { entries, next }))
    }
    NODE_INTERNAL => {
      let remaining_entries = buf.len().saturating_sub(r.pos) / INTERNAL_ENTRY_OVERHEAD;
      let cap = count.min(remaining_entries);
      let mut keys: Vec<Vec<u8>> = Vec::with_capacity(cap);
      let mut children = Vec::with_capacity(cap.saturating_add(1));
      children.push(r.u64()?);

      for _ in 0..count {
        let klen = r.u16()? as usize;
        if klen > MAX_KEY_LEN {
          return Err(r.corrupt("internal key exceeds MAX_KEY_LEN"));
        }

        let key = r.take(klen)?.to_vec();
        if let Some(prev_key) = keys.last() && prev_key.as_slice() >= key.as_slice() {
          return Err(r.corrupt("internal keys not in strictly ascending order"));
        }

        keys.push(key);
        children.push(r.u64()?);
      }

      Ok(Node::Internal(Internal { keys, children }))
    }
    _ => Err(r.corrupt("unknown node type")),
  }
}

fn too_big(page_id: u64) -> BTreeError {
  BTreeError::CorruptNode { page_id, reason: "node does not fit in a page" }
}

fn check_key(len: usize) -> Result<()> {
  if len > MAX_KEY_LEN {
    return Err(BTreeError::KeyTooLarge { len, max: MAX_KEY_LEN });
  }
  Ok(())
}

fn check_value(len: usize) -> Result<()> {
  if len > MAX_VALUE_LEN {
    return Err(BTreeError::ValueTooLarge { len, max: MAX_VALUE_LEN });
  }
  Ok(())
}

#[allow(dead_code)]
fn encode_leaf(page_id: u64, leaf: &Leaf) -> Result<[u8; PAGE_SIZE_USIZE]> {
  for (k, val) in &leaf.entries {
    check_key(k.len())?;
    check_value(val.len())?;
  }
  
  if leaf.size() > PAGE_SIZE_USIZE {
    return Err(too_big(page_id));
  }
  
  let mut v = Vec::with_capacity(leaf.size());
  v.push(NODE_LEAF);
  v.extend_from_slice(&(leaf.entries.len() as u16).to_le_bytes());
  v.extend_from_slice(&leaf.next.to_le_bytes());

  for (k, val) in &leaf.entries {
    v.extend_from_slice(&(k.len() as u16).to_le_bytes());
    v.extend_from_slice(&(val.len() as u16).to_le_bytes());
    v.extend_from_slice(k);
    v.extend_from_slice(val);
  }

  let mut buf = [0u8; PAGE_SIZE_USIZE];
  buf[..v.len()].copy_from_slice(&v);
  
  Ok(buf)
}

#[allow(dead_code)]
fn encode_internal(page_id: u64, node: &Internal) -> Result<[u8; PAGE_SIZE_USIZE]> {
  if node.children.len() != node.keys.len() + 1 {
    return Err(BTreeError::CorruptNode {
      page_id,
      reason: "internal node child count != key count + 1",
    });
  }

  for k in &node.keys {
    check_key(k.len())?;
  }
  
  if node.size() > PAGE_SIZE_USIZE {
    return Err(too_big(page_id));
  }

  let mut v = Vec::with_capacity(node.size());
  v.push(NODE_INTERNAL);
  v.extend_from_slice(&(node.keys.len() as u16).to_le_bytes());
  v.extend_from_slice(&node.children[0].to_le_bytes());

  for (k, child) in node.keys.iter().zip(&node.children[1..]) {
    v.extend_from_slice(&(k.len() as u16).to_le_bytes());
    v.extend_from_slice(k);
    v.extend_from_slice(&child.to_le_bytes());
  }

  let mut buf = [0u8; PAGE_SIZE_USIZE];
  buf[..v.len()].copy_from_slice(&v);
  
  Ok(buf)
}
