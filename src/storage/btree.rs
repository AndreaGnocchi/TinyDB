use std::{error::Error, fmt, ops::Bound};

use crate::storage::paging::pager::{NO_PAGE, PAGE_SIZE_USIZE, Pager, PagerError};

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

  pub fn create(pager: &mut Pager) -> Result<Self> {
    let root = pager.allocate_page()?;
    pager.write_page(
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

  pub fn open_or_create_catalog(pager: &mut Pager) -> Result<Self> {
    if pager.header.catalog_root == NO_PAGE {
      let mut tree = Self::create(pager)?;
      tree.is_catalog = true;
      let old = pager.header.catalog_root;
      pager.header.catalog_root = tree.root;
      if let Err(e) = pager.write_header() {
        pager.header.catalog_root = old;
        return Err(e.into());
      }
      Ok(tree)
    } else {
      Ok(Self {
        root: pager.header.catalog_root,
        is_catalog: true,
      })
    }
  }

  pub fn save_catalog_root(&self, pager: &mut Pager) -> Result<()> {
    if pager.header.catalog_root != self.root {
      let old = pager.header.catalog_root;
      pager.header.catalog_root = self.root;
      if let Err(e) = pager.write_header() {
        pager.header.catalog_root = old;
        return Err(e.into());
      }
    }
    Ok(())
  }

  pub fn root(&self) -> u64 {
    self.root
  }

  fn set_root(&mut self, pager: &mut Pager, new_root: u64) -> Result<()> {
    let old = self.root;
    self.root = new_root;
    if self.is_catalog
      && let Err(e) = self.save_catalog_root(pager)
    {
      self.root = old;
      return Err(e);
    }
    Ok(())
  }

  fn read_node(pager: &mut Pager, page_id: u64) -> Result<Node> {
    let mut buf = [0u8; PAGE_SIZE_USIZE];
    pager.read_page(page_id, &mut buf)?;
    decode_node(page_id, &buf)
  }

  fn write_leaf(pager: &mut Pager, page_id: u64, leaf: &Leaf) -> Result<()> {
    Ok(pager.write_page(page_id, &encode_leaf(page_id, leaf)?)?)
  }

  fn write_internal(pager: &mut Pager, page_id: u64, node: &Internal) -> Result<()> {
    Ok(pager.write_page(page_id, &encode_internal(page_id, node)?)?)
  }

  pub fn get(&self, pager: &mut Pager, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut page = self.root;
    loop {
      match Self::read_node(pager, page)? {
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
    pager: &mut Pager,
    key: &[u8],
    value: &[u8],
  ) -> Result<Option<Vec<u8>>> {
    check_key(key.len())?;
    check_value(value.len())?;

    let root = self.root;
    let (old, split) = Self::insert_rec(pager, root, key, value)?;
    if let Some((sep, right)) = split {
      let new_root = pager.allocate_page()?;
      Self::write_internal(
        pager,
        new_root,
        &Internal {
          keys: vec![sep],
          children: vec![root, right],
        },
      )?;
      self.set_root(pager, new_root)?;
    }

    Ok(old)
  }

  fn insert_rec(
    pager: &mut Pager,
    page_id: u64,
    key: &[u8],
    value: &[u8],
  ) -> Result<InsertOutcome> {
    match Self::read_node(pager, page_id)? {
      Node::Leaf(mut leaf) => {
        let old = match leaf.find(key) {
          Ok(i) => Some(std::mem::replace(&mut leaf.entries[i].1, value.to_vec())),
          Err(i) => {
            leaf.entries.insert(i, (key.to_vec(), value.to_vec()));
            None
          }
        };
        if leaf.size() <= PAGE_SIZE_USIZE {
          Self::write_leaf(pager, page_id, &leaf)?;
          return Ok((old, None));
        }

        let new_id = pager.allocate_page()?;
        let right = leaf.split_off_right();
        leaf.next = new_id;
        let sep = right.entries[0].0.clone();
        Self::write_leaf(pager, new_id, &right)?;
        Self::write_leaf(pager, page_id, &leaf)?;

        Ok((old, Some((sep, new_id))))
      }
      Node::Internal(mut node) => {
        let idx = node.child_index(key);
        let (old, split) = Self::insert_rec(pager, node.children[idx], key, value)?;
        let Some((sep, right_id)) = split else {
          return Ok((old, None));
        };

        node.keys.insert(idx, sep);
        node.children.insert(idx + 1, right_id);
        if node.size() <= PAGE_SIZE_USIZE {
          Self::write_internal(pager, page_id, &node)?;
          return Ok((old, None));
        }

        let new_id = pager.allocate_page()?;
        let (promoted, right) = node.split();
        Self::write_internal(pager, new_id, &right)?;
        Self::write_internal(pager, page_id, &node)?;

        Ok((old, Some((promoted, new_id))))
      }
    }
  }

  pub fn delete(&mut self, pager: &mut Pager, key: &[u8]) -> Result<Option<Vec<u8>>> {
    if key.len() > MAX_KEY_LEN {
      return Ok(None);
    }

    let root = self.root;
    let (old, _, promoted) = Self::delete_rec(pager, root, key)?;
    if let Some((promoted_key, right_page_id)) = promoted {
      let new_root_id = pager.allocate_page()?;
      Self::write_internal(
        pager,
        new_root_id,
        &Internal {
          keys: vec![promoted_key],
          children: vec![root, right_page_id],
        },
      )?;
      self.set_root(pager, new_root_id)?;
    }

    if old.is_some() {
      self.collapse_root(pager)?;
    }

    Ok(old)
  }

  fn delete_rec(pager: &mut Pager, page_id: u64, key: &[u8]) -> DeleteRecReturn {
    match Self::read_node(pager, page_id)? {
      Node::Leaf(mut leaf) => {
        let Ok(i) = leaf.find(key) else {
          return Ok((None, false, None));
        };

        let (_, old) = leaf.entries.remove(i);
        Self::write_leaf(pager, page_id, &leaf)?;

        Ok((Some(old), leaf.size() < MIN_FILL, None))
      }
      Node::Internal(mut node) => {
        let idx = node.child_index(key);
        let (old, child_underflow, child_split) =
          Self::delete_rec(pager, node.children[idx], key)?;

        if old.is_none() {
          return Ok((None, false, None));
        }

        if let Some((promoted_key, right_page_id)) = child_split {
          node.keys.insert(idx, promoted_key);
          node.children.insert(idx + 1, right_page_id);
        }

        if child_underflow {
          Self::rebalance_child(pager, page_id, &mut node, idx)?;
        }

        if node.size() <= PAGE_SIZE_USIZE {
          Self::write_internal(pager, page_id, &node)?;
          return Ok((old, node.size() < MIN_FILL, None));
        }

        let new_id = pager.allocate_page()?;
        let (promoted, right) = node.split();
        Self::write_internal(pager, new_id, &right)?;
        Self::write_internal(pager, page_id, &node)?;

        Ok((old, node.size() < MIN_FILL, Some((promoted, new_id))))
      }
    }
  }

  fn rebalance_child(
    pager: &mut Pager,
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
      Self::read_node(pager, left_id)?,
      Self::read_node(pager, right_id)?,
    ) {
      (Node::Leaf(mut left), Node::Leaf(right)) => {
        left.next = right.next;
        left.entries.extend(right.entries);

        if left.size() <= PAGE_SIZE_USIZE {
          Self::write_leaf(pager, left_id, &left)?;
          parent.keys.remove(li);
          parent.children.remove(li + 1);
          pager.free_page(right_id)?;
        } else {
          let new_right = left.split_off_right();
          left.next = right_id;
          parent.keys[li] = new_right.entries[0].0.clone();
          Self::write_leaf(pager, left_id, &left)?;
          Self::write_leaf(pager, right_id, &new_right)?;
        }
      }
      (Node::Internal(mut left), Node::Internal(right)) => {
        left.keys.push(parent.keys[li].clone());
        left.keys.extend(right.keys);
        left.children.extend(right.children);

        if left.size() <= PAGE_SIZE_USIZE {
          Self::write_internal(pager, left_id, &left)?;
          parent.keys.remove(li);
          parent.children.remove(li + 1);
          pager.free_page(right_id)?;
        } else {
          let (promoted, new_right) = left.split();
          parent.keys[li] = promoted;
          Self::write_internal(pager, left_id, &left)?;
          Self::write_internal(pager, right_id, &new_right)?;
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

  fn collapse_root(&mut self, pager: &mut Pager) -> Result<()> {
    loop {
      let root = self.root;
      match Self::read_node(pager, root)? {
        Node::Internal(n) if n.keys.is_empty() => {
          let Some(&only_child) = n.children.first() else {
            return Ok(());
          };

          self.set_root(pager, only_child)?;
          pager.free_page(root)?;
        }
        _ => return Ok(()),
      }
    }
  }

  pub fn range(
    &self,
    pager: &mut Pager,
    start: Bound<&[u8]>,
    end: Bound<&[u8]>,
  ) -> Result<Vec<Entry>> {
    let mut page = self.root;
    let mut cur = loop {
      match Self::read_node(pager, page)? {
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
      if hops > pager.num_pages() {
        return Err(BTreeError::CorruptNode {
          page_id: next,
          reason: "leaf chain has a cycle",
        });
      }
      cur = match Self::read_node(pager, next)? {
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

  pub fn scan_all(&self, pager: &mut Pager) -> Result<Vec<Entry>> {
    self.range(pager, Bound::Unbounded, Bound::Unbounded)
  }

  pub fn check(&self, pager: &mut Pager) -> Result<TreeStats> {
    struct Walk {
      leaf_depth: Option<usize>,
      leaves: Vec<(u64, u64)>,
      stats: TreeStats,
    }

    fn bad(page_id: u64, reason: &'static str) -> BTreeError {
      BTreeError::CorruptNode { page_id, reason }
    }

    fn walk(
      pager: &mut Pager,
      page_id: u64,
      lo: Option<&[u8]>,
      hi: Option<&[u8]>,
      depth: usize,
      is_root: bool,
      w: &mut Walk,
    ) -> Result<()> {
      let in_bounds = |k: &[u8]| lo.is_none_or(|l| k >= l) && hi.is_none_or(|h| k < h);

      match BTree::read_node(pager, page_id)? {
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
            walk(pager, child, child_lo, child_hi, depth + 1, false, w)?;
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
    walk(pager, root, None, None, 1, true, &mut w)?;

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
