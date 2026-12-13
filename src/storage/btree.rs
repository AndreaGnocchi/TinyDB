use std::{error::Error, fmt, ops::Bound};

use crate::storage::paging::{buffer_pool::{BufferPool, PoolError}, pager::{NO_PAGE, PAGE_SIZE_USIZE, PagerError}};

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
  Pool(PoolError),
  KeyTooLarge { len: usize, max: usize },
  ValueTooLarge { len: usize, max: usize },
  CorruptNode { page_id: u64, reason: &'static str },
}

pub type Result<T> = std::result::Result<T, BTreeError>;

impl fmt::Display for BTreeError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      BTreeError::Pager(e) => write!(f, "pager error: {e}"),
      BTreeError::Pool(e) => write!(f, "buffer pool error: {e}"),
      BTreeError::KeyTooLarge { len, max } => {
        write!(f, "key of {len} bytes exceeds maximum of {max}")
      }
      BTreeError::ValueTooLarge { len, max } => {
        write!(f, "value of {len} bytes exceeds maximum of {max}")
      }
      BTreeError::CorruptNode { page_id, reason } => {
        write!(f, "corrupt node at page {page_id}: {reason}")
      }
    }
  }
}

impl Error for BTreeError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      BTreeError::Pager(e) => Some(e),
      BTreeError::Pool(e) => Some(e),
      _ => None,
    }
  }
}

impl From<PagerError> for BTreeError {
  fn from(e: PagerError) -> Self {
    Self::Pager(e)
  }
}

impl From<PoolError> for BTreeError {
  fn from(e: PoolError) -> Self {
    match e {
      PoolError::Pager(e) => Self::Pager(e),
      other => Self::Pool(other),
    }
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
    self.entries
      .binary_search_by(|(k, _)| k.as_slice().cmp(key))
  }

  fn split_off_right(&mut self) -> Leaf {
    let sizes: Vec<usize> = self.entries.iter().map(leaf_entry_size).collect();
    let at = best_split(&sizes);
    Leaf {
      entries: self.entries.split_off(at),
      next: self.next,
    }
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
    INTERNAL_HEADER
      + self
      .keys
      .iter()
      .map(|k| internal_entry_size(k))
      .sum::<usize>()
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

    (
      promoted,
      Internal {
        keys: right_keys,
        children: right_children,
      },
    )
  }
}

struct Reader<'a> {
  buf: &'a [u8],
  pos: usize,
  page_id: u64,
}

impl<'a> Reader<'a> {
  fn corrupt(&self, reason: &'static str) -> BTreeError {
    BTreeError::CorruptNode {
      page_id: self.page_id,
      reason,
    }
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

fn decode_node(page_id: u64, buf: &[u8; PAGE_SIZE_USIZE]) -> Result<Node> {
  let mut r = Reader {
    buf,
    pos: 0,
    page_id,
  };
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
        if let Some((prev_key, _)) = entries.last()
          && prev_key.as_slice() >= key.as_slice()
        {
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
        if let Some(prev_key) = keys.last()
          && prev_key.as_slice() >= key.as_slice()
        {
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
  BTreeError::CorruptNode {
    page_id,
    reason: "node does not fit in a page",
  }
}

fn check_key(len: usize) -> Result<()> {
  if len > MAX_KEY_LEN {
    return Err(BTreeError::KeyTooLarge {
      len,
      max: MAX_KEY_LEN,
    });
  }
  Ok(())
}

fn check_value(len: usize) -> Result<()> {
  if len > MAX_VALUE_LEN {
    return Err(BTreeError::ValueTooLarge {
      len,
      max: MAX_VALUE_LEN,
    });
  }
  Ok(())
}

fn encode_leaf(page_id: u64, leaf: &Leaf) -> Result<[u8; PAGE_SIZE_USIZE]> {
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

fn encode_internal(page_id: u64, node: &Internal) -> Result<[u8; PAGE_SIZE_USIZE]> {
  if node.children.len() != node.keys.len() + 1 {
    return Err(BTreeError::CorruptNode {
      page_id,
      reason: "internal node child count != key count + 1",
    });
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

type InsertOutcome = (Option<Vec<u8>>, Option<(Vec<u8>, u64)>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeStats {
  pub depth: usize,
  pub internal_nodes: u64,
  pub leaf_nodes: u64,
  pub entries: u64,
}

pub struct BTree {
  root: u64,
  is_catalog: bool,
}

type DeleteRecReturn = Result<(Option<Vec<u8>>, bool, Option<(Vec<u8>, u64)>)>;

impl BTree {
  pub fn open(root: u64) -> Self {
    Self {
      root,
      is_catalog: false,
    }
  }

  fn finish<T>(pool: &mut BufferPool, result: Result<T>) -> Result<T> {
    if pool.in_txn {
      return result;
    }
    
    let result = result.and_then(|value| {
      pool.commit()?;
      Ok(value)
    });
    if result.is_err() {
      let _ = pool.rollback();
    }

    result
  }

  pub fn create(pool: &mut BufferPool) -> Result<Self> {
    let tree = Self::create_uncommitted(pool);
    Self::finish(pool, tree)
  }

  fn create_uncommitted(pool: &mut BufferPool) -> Result<Self> {
    let root = pool.allocate_page()?;
    pool.write_page(
      root,
      &encode_leaf(
        root,
        &Leaf {
          entries: Vec::new(),
          next: NO_PAGE,
        },
      )?,
    )?;
    Ok(Self {
      root,
      is_catalog: false,
    })
  }

  pub fn open_or_create_catalog(pool: &mut BufferPool) -> Result<Self> {
    let catalog_root = pool.header().catalog_root;
    if catalog_root == NO_PAGE {
      let tree = Self::create_uncommitted(pool).and_then(|mut tree| {
        tree.is_catalog = true;
        pool.set_catalog_root(tree.root)?;
        Ok(tree)
      });
      Self::finish(pool, tree)
    } else {
      Ok(Self {
        root: catalog_root,
        is_catalog: true,
      })
    }
  }

  pub fn save_catalog_root(&self, pool: &mut BufferPool) -> Result<()> {
    let saved = pool.set_catalog_root(self.root).map_err(BTreeError::from);
    Self::finish(pool, saved)
  }

  pub fn root(&self) -> u64 {
    self.root
  }

  fn set_root(&mut self, pool: &mut BufferPool, new_root: u64) -> Result<()> {
    let old = self.root;
    self.root = new_root;
    if self.is_catalog
      && let Err(e) = pool.set_catalog_root(new_root)
    {
      self.root = old;
      return Err(e.into());
    }
    Ok(())
  }

  fn read_node(pool: &mut BufferPool, page_id: u64) -> Result<Node> {
    let mut buf = [0u8; PAGE_SIZE_USIZE];
    pool.read_page(page_id, &mut buf)?;
    decode_node(page_id, &buf)
  }

  fn write_leaf(pool: &mut BufferPool, page_id: u64, leaf: &Leaf) -> Result<()> {
    Ok(pool.write_page(page_id, &encode_leaf(page_id, leaf)?)?)
  }

  fn write_internal(pool: &mut BufferPool, page_id: u64, node: &Internal) -> Result<()> {
    Ok(pool.write_page(page_id, &encode_internal(page_id, node)?)?)
  }

  pub fn get(&self, pool: &mut BufferPool, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut page = self.root;
    loop {
      match Self::read_node(pool, page)? {
        Node::Internal(n) => page = n.children[n.child_index(key)],
        Node::Leaf(mut leaf) => {
          return Ok(match leaf.find(key) {
            Ok(i) => Some(std::mem::take(&mut leaf.entries[i].1)),
            Err(_) => None,
          });
        }
      }
    }
  }

  pub fn insert(
    &mut self,
    pool: &mut BufferPool,
    key: &[u8],
    value: &[u8],
  ) -> Result<Option<Vec<u8>>> {
    check_key(key.len())?;
    check_value(value.len())?;

    let saved_root = self.root;
    let result = self.insert_uncommitted(pool, key, value);
    let result = Self::finish(pool, result);
    if result.is_err() {
      self.root = saved_root;
    }

    result
  }

  fn insert_uncommitted(
    &mut self,
    pool: &mut BufferPool,
    key: &[u8],
    value: &[u8],
  ) -> Result<Option<Vec<u8>>> {
    let root = self.root;
    let (old, split) = Self::insert_rec(pool, root, key, value)?;
    if let Some((sep, right)) = split {
      let new_root = pool.allocate_page()?;
      Self::write_internal(
        pool,
        new_root,
        &Internal {
          keys: vec![sep],
          children: vec![root, right],
        },
      )?;
      self.set_root(pool, new_root)?;
    }

    Ok(old)
  }

  fn insert_rec(
    pool: &mut BufferPool,
    page_id: u64,
    key: &[u8],
    value: &[u8],
  ) -> Result<InsertOutcome> {
    match Self::read_node(pool, page_id)? {
      Node::Leaf(mut leaf) => {
        let old = match leaf.find(key) {
          Ok(i) => Some(std::mem::replace(&mut leaf.entries[i].1, value.to_vec())),
          Err(i) => {
            leaf.entries.insert(i, (key.to_vec(), value.to_vec()));
            None
          }
        };
        if leaf.size() <= PAGE_SIZE_USIZE {
          Self::write_leaf(pool, page_id, &leaf)?;
          return Ok((old, None));
        }

        let new_id = pool.allocate_page()?;
        let right = leaf.split_off_right();
        leaf.next = new_id;
        let sep = right.entries[0].0.clone();
        Self::write_leaf(pool, new_id, &right)?;
        Self::write_leaf(pool, page_id, &leaf)?;

        Ok((old, Some((sep, new_id))))
      }
      Node::Internal(mut node) => {
        let idx = node.child_index(key);
        let (old, split) = Self::insert_rec(pool, node.children[idx], key, value)?;
        let Some((sep, right_id)) = split else {
          return Ok((old, None));
        };

        node.keys.insert(idx, sep);
        node.children.insert(idx + 1, right_id);
        if node.size() <= PAGE_SIZE_USIZE {
          Self::write_internal(pool, page_id, &node)?;
          return Ok((old, None));
        }

        let new_id = pool.allocate_page()?;
        let (promoted, right) = node.split();
        Self::write_internal(pool, new_id, &right)?;
        Self::write_internal(pool, page_id, &node)?;

        Ok((old, Some((promoted, new_id))))
      }
    }
  }

  pub fn delete(&mut self, pool: &mut BufferPool, key: &[u8]) -> Result<Option<Vec<u8>>> {
    if key.len() > MAX_KEY_LEN {
      return Ok(None);
    }

    let saved_root = self.root;
    let result = self.delete_uncommitted(pool, key);
    let result = Self::finish(pool, result);
    if result.is_err() {
      self.root = saved_root;
    }

    result
  }

  fn delete_uncommitted(&mut self, pool: &mut BufferPool, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let root = self.root;
    let (old, _, promoted) = Self::delete_rec(pool, root, key)?;
    if let Some((promoted_key, right_page_id)) = promoted {
      let new_root_id = pool.allocate_page()?;
      Self::write_internal(
        pool,
        new_root_id,
        &Internal {
          keys: vec![promoted_key],
          children: vec![root, right_page_id],
        },
      )?;
      self.set_root(pool, new_root_id)?;
    }

    if old.is_some() {
      self.collapse_root(pool)?;
    }

    Ok(old)
  }

  fn delete_rec(pool: &mut BufferPool, page_id: u64, key: &[u8]) -> DeleteRecReturn {
    match Self::read_node(pool, page_id)? {
      Node::Leaf(mut leaf) => {
        let Ok(i) = leaf.find(key) else {
          return Ok((None, false, None));
        };

        let (_, old) = leaf.entries.remove(i);
        Self::write_leaf(pool, page_id, &leaf)?;

        Ok((Some(old), leaf.size() < MIN_FILL, None))
      }
      Node::Internal(mut node) => {
        let idx = node.child_index(key);
        let (old, child_underflow, child_split) =
          Self::delete_rec(pool, node.children[idx], key)?;

        if old.is_none() {
          return Ok((None, false, None));
        }

        if let Some((promoted_key, right_page_id)) = child_split {
          node.keys.insert(idx, promoted_key);
          node.children.insert(idx + 1, right_page_id);
        }

        if child_underflow {
          Self::rebalance_child(pool, page_id, &mut node, idx)?;
        }

        if node.size() <= PAGE_SIZE_USIZE {
          Self::write_internal(pool, page_id, &node)?;
          return Ok((old, node.size() < MIN_FILL, None));
        }

        let new_id = pool.allocate_page()?;
        let (promoted, right) = node.split();
        Self::write_internal(pool, new_id, &right)?;
        Self::write_internal(pool, page_id, &node)?;

        Ok((old, node.size() < MIN_FILL, Some((promoted, new_id))))
      }
    }
  }

  fn rebalance_child(
    pool: &mut BufferPool,
    parent_id: u64,
    parent: &mut Internal,
    idx: usize,
  ) -> Result<()> {
    if parent.children.len() < 2 {
      return Err(BTreeError::CorruptNode {
        page_id: parent_id,
        reason: "rebalance on a parent with fewer than 2 children",
      });
    }

    let li = if idx + 1 < parent.children.len() {
      idx
    } else {
      idx - 1
    };
    let (left_id, right_id) = (parent.children[li], parent.children[li + 1]);

    match (
      Self::read_node(pool, left_id)?,
      Self::read_node(pool, right_id)?,
    ) {
      (Node::Leaf(mut left), Node::Leaf(right)) => {
        left.next = right.next;
        left.entries.extend(right.entries);

        if left.size() <= PAGE_SIZE_USIZE {
          Self::write_leaf(pool, left_id, &left)?;
          parent.keys.remove(li);
          parent.children.remove(li + 1);
          pool.free_page(right_id)?;
        } else {
          let new_right = left.split_off_right();
          left.next = right_id;
          parent.keys[li] = new_right.entries[0].0.clone();
          Self::write_leaf(pool, left_id, &left)?;
          Self::write_leaf(pool, right_id, &new_right)?;
        }
      }
      (Node::Internal(mut left), Node::Internal(right)) => {
        left.keys.push(parent.keys[li].clone());
        left.keys.extend(right.keys);
        left.children.extend(right.children);

        if left.size() <= PAGE_SIZE_USIZE {
          Self::write_internal(pool, left_id, &left)?;
          parent.keys.remove(li);
          parent.children.remove(li + 1);
          pool.free_page(right_id)?;
        } else {
          let (promoted, new_right) = left.split();
          parent.keys[li] = promoted;
          Self::write_internal(pool, left_id, &left)?;
          Self::write_internal(pool, right_id, &new_right)?;
        }
      }
      _ => {
        return Err(BTreeError::CorruptNode {
          page_id: right_id,
          reason: "sibling node types differ",
        });
      }
    }

    Ok(())
  }

  fn collapse_root(&mut self, pool: &mut BufferPool) -> Result<()> {
    loop {
      let root = self.root;
      match Self::read_node(pool, root)? {
        Node::Internal(n) if n.keys.is_empty() => {
          let Some(&only_child) = n.children.first() else {
            return Ok(());
          };

          self.set_root(pool, only_child)?;
          pool.free_page(root)?;
        }
        _ => return Ok(()),
      }
    }
  }

  pub fn range(
    &self,
    pool: &mut BufferPool,
    start: Bound<&[u8]>,
    end: Bound<&[u8]>,
  ) -> Result<Vec<Entry>> {
    let mut page = self.root;
    let mut cur = loop {
      match Self::read_node(pool, page)? {
        Node::Internal(n) => {
          page = match start {
            Bound::Unbounded => n.children[0],
            Bound::Included(k) | Bound::Excluded(k) => n.children[n.child_index(k)],
          }
        }
        Node::Leaf(leaf) => break leaf,
      }
    };

    let mut out = Vec::new();
    let mut hops = 0u64;
    loop {
      let next = cur.next;
      for (k, v) in cur.entries {
        let after_start = match start {
          Bound::Unbounded => true,
          Bound::Included(s) => k.as_slice() >= s,
          Bound::Excluded(s) => k.as_slice() > s,
        };
        if !after_start {
          continue;
        }

        let past_end = match end {
          Bound::Unbounded => false,
          Bound::Included(e) => k.as_slice() > e,
          Bound::Excluded(e) => k.as_slice() >= e,
        };
        if past_end {
          return Ok(out);
        }
        out.push((k, v));
      }

      if next == NO_PAGE {
        return Ok(out);
      }

      hops += 1;
      if hops > pool.num_pages() {
        return Err(BTreeError::CorruptNode {
          page_id: next,
          reason: "leaf chain has a cycle",
        });
      }
      cur = match Self::read_node(pool, next)? {
        Node::Leaf(leaf) => leaf,
        Node::Internal(_) => {
          return Err(BTreeError::CorruptNode {
            page_id: next,
            reason: "leaf chain points at internal node",
          });
        }
      };
    }
  }

  pub fn scan_all(&self, pool: &mut BufferPool) -> Result<Vec<Entry>> {
    self.range(pool, Bound::Unbounded, Bound::Unbounded)
  }

  pub fn check(&self, pool: &mut BufferPool) -> Result<TreeStats> {
    struct Walk {
      leaf_depth: Option<usize>,
      leaves: Vec<(u64, u64)>,
      stats: TreeStats,
    }

    fn bad(page_id: u64, reason: &'static str) -> BTreeError {
      BTreeError::CorruptNode { page_id, reason }
    }

    fn walk(
      pool: &mut BufferPool,
      page_id: u64,
      lo: Option<&[u8]>,
      hi: Option<&[u8]>,
      depth: usize,
      is_root: bool,
      w: &mut Walk,
    ) -> Result<()> {
      let in_bounds = |k: &[u8]| lo.is_none_or(|l| k >= l) && hi.is_none_or(|h| k < h);

      match BTree::read_node(pool, page_id)? {
        Node::Leaf(leaf) => {
          if leaf.entries.is_empty() && !is_root {
            return Err(bad(page_id, "empty non-root leaf"));
          }

          for pair in leaf.entries.windows(2) {
            if pair[0].0 >= pair[1].0 {
              return Err(bad(page_id, "leaf keys not strictly increasing"));
            }
          }

          if leaf.entries.iter().any(|(k, _)| !in_bounds(k)) {
            return Err(bad(page_id, "leaf key outside parent bounds"));
          }

          match w.leaf_depth {
            None => w.leaf_depth = Some(depth),
            Some(d) if d != depth => {
              return Err(bad(page_id, "leaves at different depths"));
            }
            _ => {}
          }

          w.stats.leaf_nodes += 1;
          w.stats.entries += leaf.entries.len() as u64;
          w.leaves.push((page_id, leaf.next));
        }
        Node::Internal(node) => {
          if node.keys.is_empty() {
            return Err(bad(page_id, "internal node without keys"));
          }

          for pair in node.keys.windows(2) {
            if pair[0] >= pair[1] {
              return Err(bad(page_id, "internal keys not strictly increasing"));
            }
          }

          if node.keys.iter().any(|k| !in_bounds(k)) {
            return Err(bad(page_id, "separator outside parent bounds"));
          }

          w.stats.internal_nodes += 1;
          for (i, &child) in node.children.iter().enumerate() {
            let child_lo = if i == 0 {
              lo
            } else {
              Some(node.keys[i - 1].as_slice())
            };
            let child_hi = if i == node.keys.len() {
              hi
            } else {
              Some(node.keys[i].as_slice())
            };
            walk(pool, child, child_lo, child_hi, depth + 1, false, w)?;
          }
        }
      }

      Ok(())
    }

    let mut w = Walk {
      leaf_depth: None,
      leaves: Vec::new(),
      stats: TreeStats {
        depth: 0,
        internal_nodes: 0,
        leaf_nodes: 0,
        entries: 0,
      },
    };
    let root = self.root;
    walk(pool, root, None, None, 1, true, &mut w)?;

    for pair in w.leaves.windows(2) {
      if pair[0].1 != pair[1].0 {
        return Err(bad(pair[0].0, "leaf chain does not follow key order"));
      }
    }

    if let Some(&(last, next)) = w.leaves.last()
      && next != NO_PAGE
    {
      return Err(bad(last, "last leaf has a next pointer"));
    }

    w.stats.depth = w.leaf_depth.unwrap_or(1);
    Ok(w.stats)
  }
}

#[cfg(test)]
mod tests {
  use std::{collections::BTreeMap, ops::Bound, path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

  use crate::storage::paging::pager::Pager;

  use super::*;

  struct TempDb(PathBuf);

  const POOL_FRAMES: usize = 8;

  impl TempDb {
    fn new() -> Self {
      static NEXT: AtomicU64 = AtomicU64::new(0);
      let n = NEXT.fetch_add(1, Ordering::Relaxed);
      let path =
        std::env::temp_dir().join(format!("btree-test-{}-{n}.db", std::process::id()));
      let _ = std::fs::remove_file(&path);
      Self(path)
    }

    fn open(&self) -> BufferPool {
      self.open_with(POOL_FRAMES)
    }
    fn open_with(&self, frames: usize) -> BufferPool {
      BufferPool::new(Pager::open(&self.0).unwrap(), frames)
    }
  }

  impl Drop for TempDb {
    fn drop(&mut self) {
      let _ = std::fs::remove_file(&self.0);
      let _ = std::fs::remove_file(Pager::wal_path(&self.0));
    }
  }

  fn setup_with(frames: usize) -> (BufferPool, BTree) {
    let mut pool = TempDb::new().open_with(frames);
    let tree = BTree::create(&mut pool).unwrap();
    (pool, tree)
  }

  fn new_pool() -> BufferPool {
    TempDb::new().open()
  }

  fn setup() -> (BufferPool, BTree) {
    let mut pool = new_pool();
    let tree = BTree::create(&mut pool).unwrap();
    (pool, tree)
  }

  fn key(i: u32) -> Vec<u8> {
    format!("key{i:06}").into_bytes()
  }

  fn filled(n: u32) -> (BufferPool, BTree) {
    let (mut pool, mut tree) = setup();
    for i in 0..n {
      tree.insert(&mut pool, &key(i), &[i as u8; 200]).unwrap();
    }
    (pool, tree)
  }

  struct Rng(u64);

  impl Rng {
    fn below(&mut self, n: usize) -> usize {
      self.0 ^= self.0 << 13;
      self.0 ^= self.0 >> 7;
      self.0 ^= self.0 << 17;
      (self.0 % n as u64) as usize
    }
  }

  #[test]
  fn best_split_balances_halves() {
    assert_eq!(best_split(&[1, 1]), 1);
    assert_eq!(best_split(&[1, 1, 1, 1]), 2);
    assert_eq!(best_split(&[10, 1, 1, 1]), 1);
    assert_eq!(best_split(&[1, 1, 1, 10]), 3);
  }

  #[test]
  fn best_promote_leaves_both_sides_non_empty() {
    assert_eq!(best_promote(&[1, 1, 1]), 1);
    assert_eq!(best_promote(&[100, 1, 1]), 1);
    assert_eq!(best_promote(&[1, 1, 100]), 1);
    assert_eq!(best_promote(&[1, 1, 1, 1, 1]), 2);
  }

  #[test]
  fn child_index_sends_equal_keys_right() {
    let node = Internal {
      keys: vec![b"b".to_vec(), b"d".to_vec()],
      children: vec![1, 2, 3],
    };
    for (k, want) in [("a", 0), ("b", 1), ("c", 1), ("d", 2), ("e", 2)] {
      assert_eq!(node.child_index(k.as_bytes()), want, "key {k}");
    }
  }

  #[test]
  fn leaf_round_trips() {
    let leaf = Leaf {
      entries: vec![(vec![], vec![]), (b"a".to_vec(), b"1".to_vec())],
      next: 42,
    };
    let buf = encode_leaf(1, &leaf).unwrap();
    let Node::Leaf(out) = decode_node(1, &buf).unwrap() else {
      panic!("expected leaf")
    };
    assert_eq!(out.entries, leaf.entries);
    assert_eq!(out.next, 42);
  }

  #[test]
  fn internal_round_trips() {
    let node = Internal {
      keys: vec![b"m".to_vec(), b"t".to_vec()],
      children: vec![3, 4, 5],
    };
    let buf = encode_internal(1, &node).unwrap();
    let Node::Internal(out) = decode_node(1, &buf).unwrap() else {
      panic!("expected internal")
    };
    assert_eq!(out.keys, node.keys);
    assert_eq!(out.children, node.children);
  }

  #[test]
  fn encode_rejects_bad_nodes() {
    let node = Internal {
      keys: vec![b"a".to_vec()],
      children: vec![1],
    };
    assert!(matches!(
      encode_internal(1, &node),
      Err(BTreeError::CorruptNode { .. })
    ));

    let entries = (0..10).map(|i| (key(i), vec![0; MAX_VALUE_LEN])).collect();
    let leaf = Leaf {
      entries,
      next: NO_PAGE,
    };
    assert!(matches!(
      encode_leaf(1, &leaf),
      Err(BTreeError::CorruptNode { .. })
    ));
  }

  fn page(bytes: &[u8]) -> [u8; PAGE_SIZE_USIZE] {
    let mut buf = [0; PAGE_SIZE_USIZE];
    buf[..bytes.len()].copy_from_slice(bytes);
    buf
  }

  fn reason(bytes: &[u8]) -> &'static str {
    match decode_node(7, &page(bytes)) {
      Err(BTreeError::CorruptNode { page_id: 7, reason }) => reason,
      _ => panic!("expected CorruptNode for page 7"),
    }
  }

  #[test]
  fn decode_rejects_corrupt_pages() {
    assert_eq!(reason(&[0]), "unknown node type");

    let leaf = |count: u16, body: &[u8]| {
      let mut v = vec![NODE_LEAF];
      v.extend(count.to_le_bytes());
      v.extend(NO_PAGE.to_le_bytes());
      v.extend(body);
      v
    };
    // klen = 257
    assert_eq!(reason(&leaf(1, &[1, 1, 0, 0])), "key exceeds MAX_KEY_LEN");
    // vlen = 769
    assert_eq!(
      reason(&leaf(1, &[0, 0, 1, 3])),
      "value exceeds MAX_VALUE_LEN"
    );
    assert_eq!(
      reason(&leaf(2, &[1, 0, 0, 0, b'b', 1, 0, 0, 0, b'a'])),
      "leaf keys not in strictly ascending order"
    );
    assert_eq!(
      reason(&leaf(u16::MAX, &[])),
      "leaf keys not in strictly ascending order"
    );

    let mut internal = vec![NODE_INTERNAL, 1, 0];
    internal.extend(1u64.to_le_bytes());
    internal.extend([1, 1]); // klen = 257
    assert_eq!(reason(&internal), "internal key exceeds MAX_KEY_LEN");
  }

  #[test]
  fn reader_rejects_reads_past_end() {
    let mut r = Reader {
      buf: &[1, 2, 3],
      pos: 2,
      page_id: 9,
    };
    assert!(r.take(2).is_err());
    assert!(r.take(usize::MAX).is_err());
    assert_eq!(r.take(1).unwrap(), &[3]);
  }

  #[test]
  fn empty_tree() {
    let (mut pool, mut tree) = setup();
    assert_eq!(tree.get(&mut pool, b"x").unwrap(), None);
    assert_eq!(tree.delete(&mut pool, b"x").unwrap(), None);
    assert!(tree.scan_all(&mut pool).unwrap().is_empty());
    let stats = tree.check(&mut pool).unwrap();
    assert_eq!((stats.depth, stats.leaf_nodes, stats.entries), (1, 1, 0));
  }

  #[test]
  fn insert_get_overwrite_delete() {
    let (mut pool, mut tree) = setup();
    assert_eq!(tree.insert(&mut pool, b"k", b"one").unwrap(), None);
    assert_eq!(
      tree.insert(&mut pool, b"k", b"two").unwrap(),
      Some(b"one".to_vec())
    );
    assert_eq!(tree.get(&mut pool, b"k").unwrap(), Some(b"two".to_vec()));
    assert_eq!(tree.delete(&mut pool, b"k").unwrap(), Some(b"two".to_vec()));
    assert_eq!(tree.get(&mut pool, b"k").unwrap(), None);
  }

  #[test]
  fn size_limits() {
    let (mut pool, mut tree) = setup();
    let k = [1; MAX_KEY_LEN + 1];
    let v = [2; MAX_VALUE_LEN + 1];

    tree.insert(&mut pool, &k[..MAX_KEY_LEN], &v[..MAX_VALUE_LEN])
      .unwrap();
    assert!(matches!(
      tree.insert(&mut pool, &k, b""),
      Err(BTreeError::KeyTooLarge { len: 257, max: 256 })
    ));
    assert!(matches!(
      tree.insert(&mut pool, b"", &v),
      Err(BTreeError::ValueTooLarge { len: 769, max: 768 })
    ));
    assert_eq!(tree.delete(&mut pool, &k).unwrap(), None);
    assert_eq!(tree.check(&mut pool).unwrap().entries, 1);
  }

  #[test]
  fn splitting_grows_the_tree() {
    let (mut pool, tree) = filled(1000);
    let stats = tree.check(&mut pool).unwrap();
    assert!(stats.depth >= 2);
    assert_eq!(stats.entries, 1000);
    for i in 0..1000 {
      assert_eq!(
        tree.get(&mut pool, &key(i)).unwrap(),
        Some(vec![i as u8; 200])
      );
    }
  }

  #[test]
  fn deleting_everything_collapses_to_one_leaf() {
    for reverse in [false, true] {
      let (mut pool, mut tree) = filled(500);
      let mut order: Vec<u32> = (0..500).collect();
      if reverse {
        order.reverse();
      }
      for (n, i) in order.into_iter().enumerate() {
        assert!(tree.delete(&mut pool, &key(i)).unwrap().is_some());
        if n % 25 == 0 {
          tree.check(&mut pool).unwrap();
        }
      }
      let stats = tree.check(&mut pool).unwrap();
      assert_eq!(
        (
          stats.depth,
          stats.internal_nodes,
          stats.leaf_nodes,
          stats.entries
        ),
        (1, 0, 1, 0)
      );
    }
  }

  #[test]
  fn range_honours_every_bound_kind() {
    let (mut pool, tree) = filled(200);
    let model: Vec<Vec<u8>> = (0..200).map(key).collect();
    let (lo, hi) = (key(37), key(151));
    let bounds = |k: &'_ [u8]| -> [Bound<Vec<u8>>; 3] {
      [
        Bound::Unbounded,
        Bound::Included(k.to_vec()),
        Bound::Excluded(k.to_vec()),
      ]
    };

    for start in bounds(&lo) {
      for end in bounds(&hi) {
        let s = start.as_ref().map(Vec::as_slice);
        let e = end.as_ref().map(Vec::as_slice);
        let got: Vec<_> = tree
          .range(&mut pool, s, e)
          .unwrap()
          .into_iter()
          .map(|x| x.0)
          .collect();
        let want: Vec<_> = model
          .iter()
          .filter(|k| std::ops::RangeBounds::contains(&(s, e), &k.as_slice()))
          .cloned()
          .collect();
        assert_eq!(got, want, "{start:?}..{end:?}");
      }
    }

    let reversed = tree
      .range(&mut pool, Bound::Included(&hi), Bound::Included(&lo))
      .unwrap();
    assert!(reversed.is_empty());
  }

  #[test]
  fn check_detects_broken_leaf_chain() {
    let (mut pool, tree) = filled(100);
    let Node::Internal(root) = BTree::read_node(&mut pool, tree.root()).unwrap() else {
      panic!("expected internal root")
    };
    let first = root.children[0];
    let Node::Leaf(mut leaf) = BTree::read_node(&mut pool, first).unwrap() else {
      panic!("expected leaf")
    };
    leaf.next = first;
    BTree::write_leaf(&mut pool, first, &leaf).unwrap();

    assert!(matches!(
      tree.check(&mut pool),
      Err(BTreeError::CorruptNode { .. })
    ));
    assert!(tree.scan_all(&mut pool).is_err());
  }

  #[test]
  fn catalog_root_follows_splits_and_collapses() {
    let mut pool = new_pool();
    let mut tree = BTree::open_or_create_catalog(&mut pool).unwrap();
    let first_root = tree.root();

    for i in 0..100 {
      tree.insert(&mut pool, &key(i), &[0; 200]).unwrap();
    }
    assert_ne!(tree.root(), first_root);
    assert_eq!(pool.header().catalog_root, tree.root());

    for i in 0..100 {
      tree.delete(&mut pool, &key(i)).unwrap();
    }
    assert_eq!(pool.header().catalog_root, tree.root());
    assert_eq!(
      BTree::open_or_create_catalog(&mut pool).unwrap().root(),
      tree.root()
    );
  }

  #[test]
  fn ordinary_tree_leaves_catalog_root_alone() {
    let (pool, _tree) = filled(100);
    assert_eq!(pool.header().catalog_root, NO_PAGE);
  }

  #[test]
  fn data_survives_reopening_the_file() {
    let db = TempDb::new();
    {
      let mut pool = db.open();
      let mut tree = BTree::open_or_create_catalog(&mut pool).unwrap();
      for i in 0..300 {
        tree.insert(&mut pool, &key(i), &[i as u8; 200]).unwrap();
      }
      pool.commit().unwrap();
    }

    let mut pool = db.open();
    let tree = BTree::open_or_create_catalog(&mut pool).unwrap();
    assert_eq!(tree.check(&mut pool).unwrap().entries, 300);
    for i in 0..300 {
      assert_eq!(
        tree.get(&mut pool, &key(i)).unwrap(),
        Some(vec![i as u8; 200])
      );
    }
  }

  #[test]
  fn freed_pages_are_reused() {
    let (mut pool, mut tree) = filled(500);
    let pages = pool.num_pages();

    for _ in 0..3 {
      for i in 0..500 {
        tree.delete(&mut pool, &key(i)).unwrap();
      }
      for i in 0..500 {
        tree.insert(&mut pool, &key(i), &[0; 200]).unwrap();
      }
      assert_eq!(pool.num_pages(), pages);
    }
  }

  #[test]
  fn random_operations_match_model() {
    for seed in 1..=40u64 {
      let (mut pool, mut tree) = setup();
      let mut model = BTreeMap::new();
      let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));

      for step in 0..3000 {
        let id = rng.below(400);
        let mut k = format!("{id:03}").into_bytes();
        k.resize(3 + (id * 97) % (MAX_KEY_LEN - 2), b'x');

        let at = format!("seed {seed}, step {step}");
        if rng.below(5) < 3 {
          let v = vec![step as u8; rng.below(MAX_VALUE_LEN + 1)];
          let got = tree.insert(&mut pool, &k, &v).expect(&at);
          assert_eq!(got, model.insert(k, v), "{at}");
        } else {
          let got = tree.delete(&mut pool, &k).expect(&at);
          assert_eq!(got, model.remove(&k), "{at}");
        }

        if step % 100 == 0 {
          tree.check(&mut pool).expect(&at);
        }
      }

      assert_eq!(
        tree.scan_all(&mut pool).unwrap(),
        model.into_iter().collect::<Vec<_>>()
      );
      tree.check(&mut pool).unwrap();
    }
  }

  #[test]
  fn single_frame_pool_is_enough() {
    let (mut pool, mut tree) = setup_with(1);
    for i in 0..400 {
      tree.insert(&mut pool, &key(i), &[i as u8; 200]).unwrap();
    }
    assert_eq!(tree.check(&mut pool).unwrap().entries, 400);
    for i in 0..400 {
      assert_eq!(
        tree.get(&mut pool, &key(i)).unwrap(),
        Some(vec![i as u8; 200])
      );
    }
    assert!(pool.frames.iter().all(|f| f.pin_count == 0));
  }

  #[test]
  fn committed_operations_survive_a_crash() {
    let db = TempDb::new();
    {
      let mut pool = db.open();
      let mut tree = BTree::open_or_create_catalog(&mut pool).unwrap();
      for i in 0..300 {
        tree.insert(&mut pool, &key(i), &[i as u8; 200]).unwrap();
      }
      for i in (0..300).step_by(3) {
        tree.delete(&mut pool, &key(i)).unwrap();
      }
      std::mem::forget(pool);
    }

    let mut pool = db.open();
    let tree = BTree::open_or_create_catalog(&mut pool).unwrap();
    assert_eq!(tree.check(&mut pool).unwrap().entries, 200);
    for i in 0..300 {
      let expected = (i % 3 != 0).then(|| vec![i as u8; 200]);
      assert_eq!(tree.get(&mut pool, &key(i)).unwrap(), expected);
    }
  }

  #[test]
  fn unfinished_operation_is_not_visible_after_a_crash() {
    let db = TempDb::new();
    {
      let mut pool = db.open();
      let mut tree = BTree::open_or_create_catalog(&mut pool).unwrap();
      for i in 0..50 {
        tree.insert(&mut pool, &key(i), &[1; 100]).unwrap();
      }

      let root = tree.root();
      let junk = pool.allocate_page().unwrap();
      pool.write_page(junk, &[0xEE; PAGE_SIZE_USIZE]).unwrap();
      pool.write_page(root, &[0xEE; PAGE_SIZE_USIZE]).unwrap();
      pool.flush_all().unwrap();
      std::mem::forget(pool);
    }

    let mut pool = db.open();
    let tree = BTree::open_or_create_catalog(&mut pool).unwrap();
    assert_eq!(tree.check(&mut pool).unwrap().entries, 50);
  }

  #[test]
  fn failed_operation_is_rolled_back_completely() {
    let (mut pool, mut tree) = setup();
    for i in 0..200 {
      tree.insert(&mut pool, &key(i), &[7; 150]).unwrap();
    }
    let root = tree.root();
    let pages = pool.num_pages();
    let stats = tree.check(&mut pool).unwrap();

    pool.pager.header.version = 99;
    assert!(tree.insert(&mut pool, &key(1000), &[1; 150]).is_err());
    pool.pager.header.version = 99;
    assert!(tree.delete(&mut pool, &key(5)).is_err());

    assert_eq!(tree.root(), root);
    assert_eq!(pool.num_pages(), pages);
    assert_eq!(
      pool.header().version,
      1,
      "rollback reloads the committed header"
    );
    assert_eq!(tree.get(&mut pool, &key(1000)).unwrap(), None);
    assert_eq!(tree.get(&mut pool, &key(5)).unwrap(), Some(vec![7; 150]));
    assert_eq!(tree.check(&mut pool).unwrap().entries, stats.entries);

    tree.insert(&mut pool, &key(1000), &[1; 150]).unwrap();
    assert_eq!(tree.get(&mut pool, &key(1000)).unwrap(), Some(vec![1; 150]));
  }

  #[test]
  fn failed_root_split_restores_the_catalog_root() {
    let db = TempDb::new();
    let mut pool = db.open();
    let mut tree = BTree::open_or_create_catalog(&mut pool).unwrap();
    let root = tree.root();

    let mut i = 0;
    while tree.root() == root {
      tree.insert(&mut pool, &key(i), &[3; 200]).unwrap();
      i += 1;
    }
    let grown_root = tree.root();

    pool.pager.header.version = 99;
    let before = tree.check(&mut pool).unwrap().entries;
    assert!(tree.insert(&mut pool, &key(5000), &[3; 200]).is_err());
    assert_eq!(tree.root(), grown_root);
    assert_eq!(pool.header().catalog_root, grown_root);
    assert_eq!(tree.check(&mut pool).unwrap().entries, before);
  }

  #[test]
  fn dirty_pages_reach_disk_on_drop() {
    let db = TempDb::new();
    {
      let mut pool = db.open();
      let mut tree = BTree::open_or_create_catalog(&mut pool).unwrap();
      for i in 0..300 {
        tree.insert(&mut pool, &key(i), &[i as u8; 200]).unwrap();
      }
    }
    let mut pool = db.open();
    let tree = BTree::open_or_create_catalog(&mut pool).unwrap();
    assert_eq!(tree.check(&mut pool).unwrap().entries, 300);
  }
  
  #[test]
  fn begin_inserts_and_rollback_leaves_tree_as_it_was() {
    let db = TempDb::new();
    let mut pool = db.open();
    let mut tree = BTree::open_or_create_catalog(&mut pool).unwrap();

    for i in 0..50 {
      tree.insert(&mut pool, &key(i), &[5; 150]).unwrap();
    }
    let root_before = tree.root();
    let stats_before = tree.check(&mut pool).unwrap();

    pool.begin().unwrap();
    for i in 100..250 {
      tree.insert(&mut pool, &key(i), &[9; 150]).unwrap();
    }
    assert!(tree.check(&mut pool).unwrap().entries > stats_before.entries);

    pool.rollback().unwrap();
    tree.root = pool.header().catalog_root;

    assert_eq!(tree.root(), root_before);
    assert_eq!(tree.check(&mut pool).unwrap(), stats_before);
  }
}
