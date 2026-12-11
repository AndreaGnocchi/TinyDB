use std::{collections::HashMap, error::Error, fmt};

use crate::storage::paging::pager::{DbHeader, NO_PAGE, PAGE_SIZE_USIZE, Pager, PagerError};

#[derive(Debug)]
pub enum PoolError {
  Pager(PagerError),
  PoolExhausted,
  PagePinned  { page_id: u64 },
  NotResident { page_id: u64 },
  NotPinned   { page_id: u64 },
}

pub type Result<T> = std::result::Result<T, PoolError>;

impl fmt::Display for PoolError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      PoolError::Pager(e) => write!(f, "pager error: {e}"),
      PoolError::PoolExhausted => write!(f, "buffer pool exhausted: all frames are pinned"),
      PoolError::PagePinned { page_id } => write!(f, "page {page_id} is currently pinned"),
      PoolError::NotResident { page_id } => write!(f, "page {page_id} is not in buffer pool"),
      PoolError::NotPinned { page_id } => write!(f, "page {page_id} is not pinned"),
    }
  }
}

impl Error for PoolError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      PoolError::Pager(e) => Some(e),
      _ => None,
    }
  }
}

impl From<PagerError> for PoolError {
  fn from(e: PagerError) -> Self {
    Self::Pager(e)
  }
}

#[derive(Clone)]
pub struct Frame {
  pub page_id: u64,
  pub data: [u8;  PAGE_SIZE_USIZE],
  pub pin_count: u32,
  pub dirty: bool,
  pub referenced: bool,
}

impl Default for Frame {
    fn default() -> Self {
      Self {
        page_id: NO_PAGE,
        data: [0u8; PAGE_SIZE_USIZE],
        pin_count: 0,
        dirty: false,
        referenced: false,
      }
    }
}

pub struct BufferPool {
  pub pager: Pager,
  pub frames: Vec<Frame>,
  pub page_table: HashMap<u64, usize>,
  pub free_list: Vec<usize>,
  pub clock_hand: usize,
}

impl Drop for BufferPool {
  fn drop(&mut self) {
    let _ = self.flush_all();
  }
}

impl BufferPool {
  pub fn new(pager: Pager, capacity: usize) -> Self {
    assert!(capacity > 0);

    let frames: Vec<Frame> = vec![Frame::default(); capacity];
    let free_list = (0..capacity).rev().collect();
    
    Self {
      pager,
      frames,
      page_table: HashMap::with_capacity(capacity),
      free_list,
      clock_hand: 0,
    }
  }

  fn check_page_id(&self, page_id: u64) -> Result<()> {
    if page_id == NO_PAGE {
      return Err(PoolError::Pager(PagerError::ReservedPageZero));
    }
    if page_id >= self.pager.num_pages() {
      return Err(PoolError::Pager(PagerError::PageOutOfBounds {
        page_id,
        page_count: self.pager.num_pages()
      }));
    }
    
    Ok(())
  }

  fn flush_frame(&mut self, frame_idx: usize) -> Result<()> {
    let f = &mut self.frames[frame_idx];
    if f.dirty {
      self.pager.write_page(f.page_id, &f.data)?;
      f.dirty = false;
    }
    
    Ok(())
  }

  fn claim_frame(&mut self) -> Result<usize> {
    if let Some(frame_idx) = self.free_list.pop() {
      return Ok(frame_idx);
    }
    
    for _ in 0..(2 * self.frames.len()) {
      let i = self.clock_hand;
      self.clock_hand = (self.clock_hand + 1) % self.frames.len();

      let page_id = {
        let f = &mut self.frames[i];
        if f.pin_count > 0 {
          continue;
        }
        if f.referenced {
          f.referenced = false;
          continue;
        }
        f.page_id
      };

      self.flush_frame(i)?;
      self.page_table.remove(&page_id);
      self.frames[i].page_id = NO_PAGE;
      return Ok(i);
    }

    Err(PoolError::PoolExhausted)
  }

  fn release_frame(&mut self, frame_idx: usize) {
    let f = &mut self.frames[frame_idx];
    f.page_id = NO_PAGE;
    f.pin_count = 0;
    f.dirty = false;
    f.referenced = false;
    self.free_list.push(frame_idx);
  }

  fn install_frame(&mut self, frame_idx: usize, page_id: u64) {
    let f = &mut self.frames[frame_idx];
    f.page_id = page_id;
    f.pin_count = 1;
    f.dirty = false;
    f.referenced = true;
    self.page_table.insert(page_id, frame_idx);
  }

  pub fn fetch_page(&mut self, page_id: u64) -> Result<usize> {
    if self.page_table.contains_key(&page_id) {
      let i = self.page_table[&page_id];
      self.frames[i].pin_count += 1;
      self.frames[i].referenced = true;
      
      return Ok(i);
    }

    self.check_page_id(page_id)?;
    let i = self.claim_frame()?;
    if let Err(e) = self.pager.read_page(page_id, &mut self.frames[i].data) {
      self.release_frame(i);
      return Err(PoolError::Pager(e));
    }
    
    self.install_frame(i, page_id);
    Ok(i)
  }

  pub fn unpin_page(&mut self, page_id: u64, is_dirty: bool) -> Result<()> {
    if !self.page_table.contains_key(&page_id) {
      return Err(PoolError::NotResident { page_id });
    }

    let f = &mut self.frames[self.page_table[&page_id]];
    if f.pin_count == 0 {
      return Err(PoolError::NotPinned { page_id });
    }
    f.pin_count -= 1;
    f.dirty = f.dirty || is_dirty;
    
    Ok(())
  }

  pub fn read_page(&mut self, page_id: u64, out: &mut [u8; PAGE_SIZE_USIZE]) -> Result<()> {
    let i = self.fetch_page(page_id)?;
    out.copy_from_slice(&self.frames[i].data);
    
    self.unpin_page(page_id, false)
  }

  pub fn write_page(&mut self, page_id: u64, src: &[u8; PAGE_SIZE_USIZE]) -> Result<()> {
    self.check_page_id(page_id)?;

    let i;
    if self.page_table.contains_key(&page_id) {
      i = self.page_table[&page_id];
    } else {
      i = self.claim_frame()?;
      self.install_frame(i, page_id);
      self.frames[i].pin_count = 0;
    }

    self.frames[i].data.copy_from_slice(src);
    self.frames[i].dirty = true;
    self.frames[i].referenced = true;
    
    Ok(())
  }

  pub fn new_page(&mut self) -> Result<(u64, usize)> {
    let i = self.claim_frame()?;

    let page_id = self.pager.allocate_page().map_err(|e| {
      self.release_frame(i);
      PoolError::Pager(e)
    })?;
    
    if self.page_table.contains_key(&page_id) {
      let old = self.page_table[&page_id];
      if self.frames[old].pin_count > 0 {
        self.release_frame(i);
        return Err(PoolError::PagePinned { page_id });
      }

      self.page_table.remove(&page_id);
      self.release_frame(old);
    }

    self.frames[i].data.fill(0);
    self.install_frame(i, page_id);
    
    Ok((page_id, i))
  }

  pub fn free_page(&mut self, page_id: u64) -> Result<()> {
    self.check_page_id(page_id)?;
    let slot = self.page_table.get(&page_id).copied();
    if let Some(i) = slot && self.frames[i].pin_count > 0 {
      return Err(PoolError::PagePinned { page_id });
    }

    if let Err(e) = self.pager.free_page(page_id) {
      if let Some(i) = slot {
        self.frames[i].dirty = true;
      }
      return Err(PoolError::Pager(e));
    }

    if let Some(i) = slot {
      self.page_table.remove(&page_id);
      self.release_frame(i);
    }
    
    Ok(())
  }
  
  pub fn flush_page(&mut self, page_id: u64) -> Result<()> {
    if !self.page_table.contains_key(&page_id) {
      return Err(PoolError::NotResident { page_id });
    }
    
    self.flush_frame(self.page_table[&page_id])
  }

  pub fn flush_all(&mut self) -> Result<()> {
    let mut dirty: Vec<usize> = (0..self.frames.len())
      .filter(|&i| self.frames[i].dirty)
      .collect();
    
    dirty.sort_unstable_by_key(|&i| self.frames[i].page_id);

    for frame_idx in dirty {
      self.flush_frame(frame_idx)?;
    }
    
    Ok(())
  }

  pub fn sync(&mut self) -> Result<()> {
    self.flush_all()?;
    self.pager.sync()?;
    
    Ok(())
  }

  pub fn close(&mut self) -> Result<()> {
    for f in &self.frames {
      if f.pin_count > 0 {
        return Err(PoolError::PagePinned { page_id: f.page_id });
      }
    }
    self.sync()
  }

  pub fn num_pages(&self) -> u64 {
    self.pager.num_pages()
  }

  pub fn header(&self) -> &DbHeader {
    self.pager.header()
  }

  pub fn set_catalog_root(&mut self, root: u64) -> Result<()> {
    if self.pager.header.catalog_root == root {
      return Ok(());
    }

    self.sync()?;

    let old = self.pager.header.catalog_root;
    self.pager.header.catalog_root = root;
    if let Err(e) = self.pager.write_header() {
      self.pager.header.catalog_root = old;
      return Err(PoolError::Pager(e));
    }
    
    self.pager.sync()?;
    
    Ok(())
  }

  pub fn allocate_page(&mut self) -> Result<u64> {
    let (id, _) = self.new_page()?;
    self.unpin_page(id, false)?;
    
    Ok(id)
  }
}
