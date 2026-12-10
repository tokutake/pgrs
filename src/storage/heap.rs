//! Heap storage with MVCC tuple headers (access/heap, storage/page in PostgreSQL).
//!
//! In memory a relation is a map from tuple id to tuple version. On disk it
//! is written as a sequence of 8 KiB slotted pages, using a layout modelled on
//! PostgreSQL's `PageHeaderData` + `ItemIdData` line pointers.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use super::codec::{Dec, Enc};
use super::mvcc::{Cid, Xid};
use crate::error::{PgError, Result};
use crate::types::Value;

pub const BLCKSZ: usize = 8192;
const PAGE_HEADER: usize = 24;
const ITEM_ID: usize = 4;
pub const MAX_TUPLE: usize = BLCKSZ - PAGE_HEADER - ITEM_ID;

pub type Tid = u64;

#[derive(Debug, Clone)]
pub struct Tuple {
    pub xmin: Xid,
    pub xmax: Xid,
    pub cmin: Cid,
    pub cmax: Cid,
    pub values: Vec<Value>,
}

/// Index key with a total order (NULLs last), used by the in-memory B-tree.
#[derive(Debug, Clone)]
pub struct Key(pub Vec<Value>);

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(other.0.iter()) {
            match a.sort_cmp(b) {
                Ordering::Equal => continue,
                o => return o,
            }
        }
        self.0.len().cmp(&other.0.len())
    }
}

/// Tids under one index key. Almost every key of a unique index (and most
/// keys of others) has a single tid, which is kept inline instead of in a
/// separately allocated vector.
#[derive(Debug, Clone)]
pub enum TidList {
    One(Tid),
    Many(Vec<Tid>),
}

impl TidList {
    #[inline]
    pub fn as_slice(&self) -> &[Tid] {
        match self {
            TidList::One(t) => std::slice::from_ref(t),
            TidList::Many(v) => v,
        }
    }
    fn push(&mut self, tid: Tid) {
        match self {
            TidList::One(t) => *self = TidList::Many(vec![*t, tid]),
            TidList::Many(v) => v.push(tid),
        }
    }
    /// Remove `tid`; returns true if the list is now empty.
    fn remove(&mut self, tid: Tid) -> bool {
        match self {
            TidList::One(t) => *t == tid,
            TidList::Many(v) => {
                v.retain(|t| *t != tid);
                match v.len() {
                    0 => true,
                    1 => {
                        *self = TidList::One(v[0]);
                        false
                    }
                    _ => false,
                }
            }
        }
    }
    fn map_tids(&mut self, f: impl Fn(Tid) -> Tid) {
        match self {
            TidList::One(t) => *t = f(*t),
            TidList::Many(v) => v.iter_mut().for_each(|t| *t = f(*t)),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct BTreeIndex {
    pub columns: Vec<usize>,
    pub map: BTreeMap<Key, TidList>,
}

impl BTreeIndex {
    pub fn key_of(&self, values: &[Value]) -> Key {
        Key(self.columns.iter().map(|&c| values[c].clone()).collect())
    }
    pub fn insert(&mut self, values: &[Value], tid: Tid) {
        match self.map.entry(self.key_of(values)) {
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(TidList::One(tid));
            }
            std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().push(tid),
        }
    }
    pub fn remove(&mut self, values: &[Value], tid: Tid) {
        let k = self.key_of(values);
        if let Some(v) = self.map.get_mut(&k) {
            if v.remove(tid) {
                self.map.remove(&k);
            }
        }
    }
    pub fn lookup(&self, key: &Key) -> &[Tid] {
        self.map.get(key).map(|v| v.as_slice()).unwrap_or(&[])
    }
}

/// Tuple versions indexed directly by tid (tids are allocated in increasing
/// order and never reused, so a slot array keeps physical order and makes
/// scans a linear walk instead of a tree traversal).
#[derive(Debug, Default, Clone)]
pub struct TupleMap {
    slots: Vec<Option<Tuple>>,
    len: usize,
    /// No live slot below this index (skips the dead prefix left by vacuum).
    start: usize,
}

impl TupleMap {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn insert(&mut self, tid: Tid, t: Tuple) -> Option<Tuple> {
        let i = tid as usize;
        if i >= self.slots.len() {
            self.slots.resize_with(i + 1, || None);
        }
        let old = self.slots[i].replace(t);
        if old.is_none() {
            self.len += 1;
            self.start = self.start.min(i);
        }
        old
    }
    pub fn remove(&mut self, tid: &Tid) -> Option<Tuple> {
        let i = *tid as usize;
        let t = self.slots.get_mut(i)?.take()?;
        self.len -= 1;
        if self.len == 0 {
            self.slots.clear();
            self.start = 0;
        } else if i == self.start {
            while self.slots[self.start].is_none() {
                self.start += 1;
            }
        }
        Some(t)
    }
    #[inline]
    pub fn get(&self, tid: &Tid) -> Option<&Tuple> {
        self.slots.get(*tid as usize)?.as_ref()
    }
    #[inline]
    pub fn get_mut(&mut self, tid: &Tid) -> Option<&mut Tuple> {
        self.slots.get_mut(*tid as usize)?.as_mut()
    }
    pub fn iter(&self) -> impl Iterator<Item = (Tid, &Tuple)> + '_ {
        let start = self.start.min(self.slots.len());
        self.slots[start..].iter().enumerate().filter_map(move |(i, t)| t.as_ref().map(|t| ((start + i) as Tid, t)))
    }
    /// Slot index range that may hold tuples (for splitting a scan).
    pub fn slot_bounds(&self) -> (usize, usize) {
        (self.start.min(self.slots.len()), self.slots.len())
    }
    /// Tuples in slots `lo..hi`, in tid order.
    pub fn slot_range(&self, lo: usize, hi: usize) -> impl Iterator<Item = &Tuple> + '_ {
        let hi = hi.min(self.slots.len());
        self.slots[lo.min(hi)..hi].iter().filter_map(|t| t.as_ref())
    }
    /// Tuples in slots `lo..hi` with their tids, in tid order.
    pub fn slot_range_tid(&self, lo: usize, hi: usize) -> impl Iterator<Item = (Tid, &Tuple)> + '_ {
        let hi = hi.min(self.slots.len());
        let lo = lo.min(hi);
        self.slots[lo..hi].iter().enumerate().filter_map(move |(i, t)| t.as_ref().map(|t| ((lo + i) as Tid, t)))
    }
    pub fn values(&self) -> impl Iterator<Item = &Tuple> + '_ {
        let start = self.start.min(self.slots.len());
        self.slots[start..].iter().filter_map(|t| t.as_ref())
    }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Tuple> + '_ {
        let start = self.start.min(self.slots.len());
        self.slots[start..].iter_mut().filter_map(|t| t.as_mut())
    }
}

impl TupleMap {
    /// Slots left empty by removed versions.
    pub fn holes(&self) -> usize {
        self.slots.len() - self.len
    }
}

impl std::ops::Index<&Tid> for TupleMap {
    type Output = Tuple;
    fn index(&self, tid: &Tid) -> &Tuple {
        self.get(tid).expect("no tuple for tid")
    }
}

#[derive(Debug, Default, Clone)]
pub struct Heap {
    pub tuples: TupleMap,
    pub next_tid: Tid,
    /// Parallel to `TableDef::indexes`.
    pub indexes: Vec<BTreeIndex>,
}

impl Heap {
    pub fn insert_tuple(&mut self, tid: Tid, t: Tuple) {
        for idx in &mut self.indexes {
            idx.insert(&t.values, tid);
        }
        if tid >= self.next_tid {
            self.next_tid = tid + 1;
        }
        self.tuples.insert(tid, t);
    }

    /// Remove many tuple versions at once (`dead` in increasing tid order).
    /// When they are a sizeable share of the heap, each index is swept once
    /// instead of looking up every removed key.
    pub fn remove_tuples(&mut self, dead: &[Tid]) {
        if self.indexes.is_empty() || dead.len() * 16 < self.tuples.len() {
            for &tid in dead {
                self.remove_tuple(tid);
            }
            return;
        }
        let mut is_dead = vec![false; self.tuples.slots.len()];
        for &tid in dead {
            if self.tuples.remove(&tid).is_some() {
                is_dead[tid as usize] = true;
            }
        }
        let gone = |t: Tid| is_dead.get(t as usize).copied().unwrap_or(false);
        for idx in &mut self.indexes {
            idx.map.retain(|_, v| match v {
                TidList::One(t) => !gone(*t),
                TidList::Many(ts) => {
                    ts.retain(|t| !gone(*t));
                    match ts.len() {
                        0 => false,
                        1 => {
                            *v = TidList::One(ts[0]);
                            true
                        }
                        _ => true,
                    }
                }
            });
        }
    }

    pub fn remove_tuple(&mut self, tid: Tid) -> Option<Tuple> {
        let t = self.tuples.remove(&tid)?;
        for idx in &mut self.indexes {
            idx.remove(&t.values, tid);
        }
        Some(t)
    }

    /// Renumber the tuples 0..n in their current order, dropping the empty
    /// slots, and rebuild the indexes. Only valid when nothing refers to
    /// tids (no running transaction and no WAL records after this point
    /// that name old tids).
    pub fn compact(&mut self) {
        let old = std::mem::take(&mut self.tuples);
        // new tid of each old slot (slots keep their order, so the index
        // entries only need their tids renumbered, not their keys rebuilt)
        let mut remap: Vec<Tid> = Vec::with_capacity(old.slots.len());
        let mut slots: Vec<Option<Tuple>> = Vec::with_capacity(old.len);
        for t in old.slots {
            remap.push(slots.len() as Tid);
            if t.is_some() {
                slots.push(t);
            }
        }
        self.tuples = TupleMap { len: slots.len(), slots, start: 0 };
        self.next_tid = self.tuples.len() as Tid;
        for idx in &mut self.indexes {
            for v in idx.map.values_mut() {
                v.map_tids(|t| remap[t as usize]);
            }
        }
    }

    pub fn alloc_tid(&mut self) -> Tid {
        let t = self.next_tid;
        self.next_tid += 1;
        t
    }

    pub fn rebuild_index(&mut self, i: usize) {
        let mut idx = BTreeIndex {
            columns: self.indexes[i].columns.clone(),
            map: BTreeMap::new(),
        };
        for (tid, t) in self.tuples.iter() {
            idx.insert(&t.values, tid);
        }
        self.indexes[i] = idx;
    }

    pub fn add_index(&mut self, columns: Vec<usize>) {
        self.indexes.push(BTreeIndex {
            columns,
            map: BTreeMap::new(),
        });
        let n = self.indexes.len() - 1;
        self.rebuild_index(n);
    }

    /// Write all tuples to a heap file in slotted-page format.
    /// Only the given tuples (already filtered for visibility) are written.
    pub fn write_file<'a>(
        path: &Path,
        tuples: impl Iterator<Item = (Tid, &'a [Value])>,
    ) -> Result<()> {
        let mut out: Vec<u8> = Vec::new();
        let mut page = Page::new();
        for (tid, values) in tuples {
            let mut e = Enc::new();
            e.u64(tid);
            e.values(values);
            if e.buf.len() > MAX_TUPLE {
                return Err(PgError::new(
                    "54000",
                    format!("row is too big: size {}, maximum size {}", e.buf.len(), MAX_TUPLE),
                ));
            }
            if !page.add(&e.buf) {
                out.extend_from_slice(&page.data);
                page = Page::new();
                assert!(page.add(&e.buf));
            }
        }
        if page.count() > 0 {
            out.extend_from_slice(&page.data);
        }
        let tmp = path.with_extension("tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&out)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn read_file(path: &Path) -> Result<Vec<(Tid, Vec<Value>)>> {
        let data = match fs::read(path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        if data.len() % BLCKSZ != 0 {
            return Err(PgError::new("XX001", format!("invalid heap file size: {}", path.display())));
        }
        let mut out = Vec::new();
        for chunk in data.chunks(BLCKSZ) {
            let page = Page { data: chunk.to_vec() };
            for item in page.items()? {
                let mut d = Dec::new(item);
                let tid = d.u64()?;
                out.push((tid, d.values()?));
            }
        }
        Ok(out)
    }
}

/// A slotted page: header, line pointers growing up, tuples growing down.
struct Page {
    data: Vec<u8>,
}

impl Page {
    fn new() -> Self {
        let mut data = vec![0u8; BLCKSZ];
        // pd_lower / pd_upper / pd_special at the same offsets as PostgreSQL
        data[12..14].copy_from_slice(&(PAGE_HEADER as u16).to_le_bytes());
        data[14..16].copy_from_slice(&(BLCKSZ as u16).to_le_bytes());
        data[16..18].copy_from_slice(&(BLCKSZ as u16).to_le_bytes());
        // pd_pagesize_version: page size | layout version 4
        data[18..20].copy_from_slice(&((BLCKSZ as u16) | 4).to_le_bytes());
        Page { data }
    }
    fn lower(&self) -> usize {
        u16::from_le_bytes([self.data[12], self.data[13]]) as usize
    }
    fn upper(&self) -> usize {
        let u = u16::from_le_bytes([self.data[14], self.data[15]]) as usize;
        if u == 0 { BLCKSZ } else { u }
    }
    fn count(&self) -> usize {
        (self.lower() - PAGE_HEADER) / ITEM_ID
    }
    fn add(&mut self, tuple: &[u8]) -> bool {
        let lower = self.lower();
        let upper = self.upper();
        let len = tuple.len();
        if lower + ITEM_ID + len > upper {
            return false;
        }
        let off = upper - len;
        self.data[off..upper].copy_from_slice(tuple);
        // ItemIdData: lp_off(15) | lp_flags(2) | lp_len(15); we use 16/16 halves.
        self.data[lower..lower + 2].copy_from_slice(&(off as u16).to_le_bytes());
        self.data[lower + 2..lower + 4].copy_from_slice(&(len as u16).to_le_bytes());
        let nl = (lower + ITEM_ID) as u16;
        self.data[12..14].copy_from_slice(&nl.to_le_bytes());
        // pd_upper can be 8192 which doesn't fit u16 in PG either; store 0 for 8192
        let nu = off as u16;
        self.data[14..16].copy_from_slice(&nu.to_le_bytes());
        true
    }
    fn items(&self) -> Result<Vec<&[u8]>> {
        let lower = self.lower();
        if !(PAGE_HEADER..=BLCKSZ).contains(&lower) {
            return Err(PgError::new("XX001", "invalid page header"));
        }
        let mut out = Vec::new();
        let mut p = PAGE_HEADER;
        while p < lower {
            let off = u16::from_le_bytes([self.data[p], self.data[p + 1]]) as usize;
            let len = u16::from_le_bytes([self.data[p + 2], self.data[p + 3]]) as usize;
            if off + len > BLCKSZ {
                return Err(PgError::new("XX001", "invalid line pointer"));
            }
            out.push(&self.data[off..off + len]);
            p += ITEM_ID;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pgrs-heap-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("16384");
        let rows: Vec<(Tid, Vec<Value>)> = (0..2000)
            .map(|i| (i, vec![Value::Int(i as i64), Value::Text(format!("row {i}"))]))
            .collect();
        Heap::write_file(&path, rows.iter().map(|(t, v)| (*t, v.as_slice()))).unwrap();
        let size = fs::metadata(&path).unwrap().len() as usize;
        assert_eq!(size % BLCKSZ, 0);
        assert!(size > BLCKSZ);
        let back = Heap::read_file(&path).unwrap();
        assert_eq!(back, rows);
        fs::remove_dir_all(&dir).unwrap();
    }
}
